// SurfaceNormals.h — vertex normals of one face's triangulation, taken from its surface.
//
// The mesher places each node ON the surface and keeps its (u,v), so the normal there is
// known; averaging the facets around the node (the previous policy) tilts it by up to half
// a facet, worst along trimmed borders and at coarse levels of detail (ONECAD-61).
#pragma once

#include <vector>

#include <Poly_Triangulation.hxx>
#include <TopoDS_Face.hxx>
#include <gp_Pnt.hxx>
#include <gp_Vec.hxx>

namespace onecad::tess {

// One unit normal per node of `triangulation`, the mesh of `face`, on the outer side of the
// triangles as emitted (wound outward, so flipped for a reversed face). `points` are the
// nodes in body space.
//
//   * regular point: the surface normal;
//   * pole or apex, or a point ON a crease inside the face, where there is none or one per
//     side (the rest of a creased face is regular): the angle-weighted blend of the surface
//     normals just inside each incident triangle;
//   * plane, or no usable surface evidence: the area-weighted facet average.
std::vector<gp_Vec> vertex_normals(const TopoDS_Face& face,
                                   const Handle(Poly_Triangulation)& triangulation,
                                   const std::vector<gp_Pnt>& points);

}  // namespace onecad::tess
