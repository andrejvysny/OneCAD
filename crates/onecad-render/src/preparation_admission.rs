//! Decides what one CPU preparation may allocate, before it allocates anything it returns.
use super::*;
use crate::silhouette::{self, Candidates};
use std::collections::VecDeque;

/// Silhouettes of the geometry one preparation adds, in the order it packs them. Each is
/// kept only while the packed total still fits what the CPU budget has to spare.
pub(super) struct NewSilhouettes {
    spare: u64,
    found: VecDeque<Candidates>,
}
impl NewSilhouettes {
    pub(super) fn find(&mut self, body: &SceneBody) -> Result<u64, RenderError> {
        // The minimum estimate already charged the smallest array.
        let charged = mesh::MIN_BUFFER_BYTES;
        let candidates = Candidates::find(&body.mesh()?, self.spare.saturating_add(charged))?;
        let bytes = candidates.packed_bytes();
        self.spare = self.spare.saturating_sub(bytes.saturating_sub(charged));
        self.found.push_back(candidates);
        Ok(bytes)
    }
}

/// The largest silhouette pass over geometry the cache does not hold.
fn scratch_bytes(
    scene: &SceneSnapshot,
    cache: &PreparationCache,
    retention: &PreparationRetention,
) -> Result<u64, RenderError> {
    scene
        .bodies()
        .iter()
        .filter(|body| cache.find(body, retention).is_none())
        .try_fold(0, |largest: u64, body| {
            Ok(largest.max(silhouette::scratch_bytes(&body.mesh()?)?))
        })
}

/// What a preparation may do, decided before it packs anything or touches the cache.
pub(super) struct Admission {
    pub gpu_bytes: u64,
    pub cpu_bytes: u64,
    pub silhouettes: VecDeque<Candidates>,
    /// The previous geometry and the new only fit after what the scene no longer uses goes.
    pub release_unused: bool,
}
impl Admission {
    pub fn check(
        scene: &SceneSnapshot,
        budget: PreparationBudget,
        cache: &PreparationCache,
        retention: &PreparationRetention,
        metadata: u64,
    ) -> Result<Self, RenderError> {
        let maximum = budget.limits.max_cpu_prepared_bytes;
        let scratch = scratch_bytes(scene, cache, retention)?;
        let retained = add(cache.cpu_bytes(), add(metadata, scratch)?)?;
        let (unused, unused_sources) = cache.unused_bytes(scene)?;
        let (_, minimum) = cache.estimates(scene, budget.max_buffer, None, retention)?;
        let Some(spare) = maximum.checked_sub(add(retained - unused, minimum)?) else {
            return Err(RenderError::Budget("CPU preparation"));
        };
        let mut silhouettes = NewSilhouettes {
            spare,
            found: VecDeque::new(),
        };
        let (geometry_bytes, new_cpu) =
            cache.estimates(scene, budget.max_buffer, Some(&mut silhouettes), retention)?;
        let placed = |body: &&SceneBody| body.occurrence_path().is_some();
        let models = scene.bodies().iter().filter(placed).count() as u64;
        let gpu_bytes = add(geometry_bytes, mul(models, 64)?)?;
        let cpu_bytes = add(retained, new_cpu)?;
        let release_unused = cpu_bytes > maximum;
        let (cpu_bytes, old_sources) = if release_unused {
            (cpu_bytes - unused, 0)
        } else {
            (cpu_bytes, unused_sources)
        };
        check_preparation_budget(scene, budget, old_sources, gpu_bytes, cpu_bytes)?;
        Ok(Self {
            gpu_bytes,
            cpu_bytes,
            silhouettes: silhouettes.found,
            release_unused,
        })
    }
}
