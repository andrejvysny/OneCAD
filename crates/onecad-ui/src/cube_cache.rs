//! The cube changes only with the camera, its place, the hover and the theme, so its geometry
//! is kept between frames. Labels are not: their glyph coordinates follow the font atlas.
use super::{CameraBasis, CubePalette, DVec3, Pos2, facets, painter, painter::Facet};
use egui::{Id, Shape, Ui};
use std::sync::Arc;

/// Bit patterns, so that equal keys mean equal input to the last bit.
type Place = [u64; 12];

fn place(basis: CameraBasis, center: Pos2, half: f64) -> Place {
    let [r, u, b] = [basis.right, basis.up, basis.back];
    let center = center.to_vec2();
    [
        r.x,
        r.y,
        r.z,
        u.x,
        u.y,
        u.z,
        b.x,
        b.y,
        b.z,
        f64::from(center.x),
        f64::from(center.y),
        half,
    ]
    .map(f64::to_bits)
}

#[derive(Clone, PartialEq)]
struct Look {
    hovered: Option<DVec3>,
    palette: CubePalette,
    scale: f32,
}

/// The geometry of the last frame; any change of its input replaces it.
#[derive(Clone, Default)]
pub(super) struct CubeCache {
    facets: Option<(Place, Arc<[Facet]>)>,
    shapes: Option<(Look, Arc<[Shape]>)>,
    #[cfg(test)]
    pub(super) builds: usize,
}

impl CubeCache {
    pub(super) fn id() -> Id {
        Id::unique("navigation-cube-geometry")
    }

    pub(super) fn take(ui: &Ui) -> Self {
        ui.data_mut(|data| data.remove_temp(Self::id()))
            .unwrap_or_default()
    }

    pub(super) fn keep(self, ui: &Ui) {
        ui.data_mut(|data| data.insert_temp(Self::id(), self));
    }

    pub(super) fn facets(&mut self, basis: CameraBasis, center: Pos2, half: f64) -> Arc<[Facet]> {
        let place = place(basis, center, half);
        if let Some((_, facets)) = self.facets.as_ref().filter(|(key, _)| *key == place) {
            return facets.clone();
        }
        let facets: Arc<[Facet]> = facets(basis, center, half).into();
        self.facets = Some((place, facets.clone()));
        self.shapes = None;
        facets
    }

    /// The cube without its labels, for the facets returned last.
    pub(super) fn shapes(
        &mut self,
        faces: &[Facet],
        hovered: Option<usize>,
        palette: CubePalette,
        scale: f32,
    ) -> Arc<[Shape]> {
        let look = Look {
            hovered: hovered.and_then(|i| faces.get(i)).map(|f| f.direction),
            palette,
            scale,
        };
        if let Some((_, shapes)) = self.shapes.as_ref().filter(|(key, _)| *key == look) {
            return shapes.clone();
        }
        #[cfg(test)]
        {
            self.builds += 1;
        }
        let shapes: Arc<[Shape]> = painter::cube_shapes(faces, look.hovered, palette, scale).into();
        self.shapes = Some((look, shapes.clone()));
        shapes
    }
}
