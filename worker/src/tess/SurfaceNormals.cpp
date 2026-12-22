// SurfaceNormals.cpp — see SurfaceNormals.h.
#include "tess/SurfaceNormals.h"

#include <algorithm>
#include <array>
#include <cmath>
#include <cstddef>
#include <optional>
#include <utility>

#include <BRepAdaptor_Surface.hxx>
#include <GeomAbs_Shape.hxx>
#include <GeomAbs_SurfaceType.hxx>
#include <Poly_Triangle.hxx>
#include <Standard_Failure.hxx>
#include <TopAbs_Orientation.hxx>
#include <gp_Pnt2d.hxx>

namespace onecad::tess {

namespace {

// Below this ratio to the longer partial derivative, a parameter direction has collapsed
// (pole, apex) or both run in parallel. Mesh nodes next to a pole are about 1e-2 away.
constexpr double kCollapsed = 1.0e-9;
// How far, as a fraction of the way into the triangle, a singular node is sampled.
constexpr double kInset = 1.0e-5;

std::optional<gp_Vec> unit(const gp_Vec& v, double floor) {
    const double length = v.Magnitude();
    if (!std::isfinite(length) || length <= floor) return std::nullopt;
    return v / length;
}

struct Partials {
    gp_Vec du, dv;
    double longest() const { return std::max(du.Magnitude(), dv.Magnitude()); }
    bool u_collapsed() const { return du.Magnitude() <= kCollapsed * longest(); }
    bool v_collapsed() const { return dv.Magnitude() <= kCollapsed * longest(); }
};

using Corners = std::array<std::size_t, 3>;

class FaceNormals {
public:
    FaceNormals(const TopoDS_Face& face, const Handle(Poly_Triangulation)& mesh,
                const std::vector<gp_Pnt>& points)
        : mesh_(mesh),
          points_(points),
          surface_(face, false),
          reversed_(face.Orientation() == TopAbs_REVERSED) {
        facet_sum_.assign(points.size(), gp_Vec(0, 0, 0));
        read_triangles();
        // On a plane the facets ARE the surface, and their average keeps axis-aligned
        // normals exact; only a node without facet area needs the surface.
        planar_ = surface_.GetType() == GeomAbs_Plane;
        creased_ = has_crease();
    }

    std::vector<gp_Vec> compute() {
        std::vector<std::optional<gp_Vec>> found(points_.size());
        bool singular = false;
        for (std::size_t i = 0; i < points_.size(); ++i) {
            const auto facets = unit(facet_sum_[i], 1e-12);
            if (planar_ && facets) {
                found[i] = facets;
                continue;
            }
            const auto exact = creased_ ? std::nullopt : regular_normal(i);
            // Shading against the emitted winding is worse than a coarse normal.
            if (exact) found[i] = facets && exact->Dot(*facets) <= 0.0 ? facets : exact;
            singular = singular || !found[i];
        }
        if (singular) blend_missing(found);
        return finish(found);
    }

private:
    void read_triangles() {
        triangles_.reserve(static_cast<std::size_t>(mesh_->NbTriangles()));
        for (int t = 1; t <= mesh_->NbTriangles(); ++t) {
            int a, b, c;
            mesh_->Triangle(t).Get(a, b, c);
            if (reversed_) std::swap(b, c);
            const Corners corners{static_cast<std::size_t>(a - 1), static_cast<std::size_t>(b - 1),
                                  static_cast<std::size_t>(c - 1)};
            triangles_.push_back(corners);
            const gp_Vec normal = facet(corners);
            for (const std::size_t corner : corners) facet_sum_[corner] += normal;
        }
    }

    gp_Vec facet(const Corners& t) const {
        return gp_Vec(points_[t[0]], points_[t[1]]).Crossed(gp_Vec(points_[t[0]], points_[t[2]]));
    }

    bool has_crease() const {
        try {
            return surface_.UContinuity() == GeomAbs_C0 || surface_.VContinuity() == GeomAbs_C0;
        } catch (const Standard_Failure&) {
            return false;
        }
    }

    gp_Pnt2d uv(std::size_t node) const { return mesh_->UVNode(static_cast<int>(node) + 1); }

    std::optional<Partials> partials(double u, double v) const {
        try {
            gp_Pnt ignored;
            Partials out;
            surface_.D1(u, v, ignored, out.du, out.dv);  // in body space: applies the location
            return out;
        } catch (const Standard_Failure&) {
            return std::nullopt;
        }
    }

    std::optional<gp_Vec> normal_of(const Partials& p) const {
        const double longest = p.longest();
        auto normal = unit(p.du.Crossed(p.dv), kCollapsed * longest * longest);
        if (normal && reversed_) normal->Reverse();
        return normal;
    }

    std::optional<gp_Vec> regular_normal(std::size_t node) const {
        if (!mesh_->HasUVNodes()) return std::nullopt;
        const gp_Pnt2d at = uv(node);
        const auto found = partials(at.X(), at.Y());
        return found ? normal_of(*found) : std::nullopt;
    }

    // The surface normal just inside a triangle, next to its corner `k`. A collapsed
    // parameter has no value of its own at the node, so it is taken from the far edge:
    // every triangle around an apex then answers with its own generator.
    std::optional<gp_Vec> normal_inside(const Corners& t, int k) const {
        if (!mesh_->HasUVNodes()) return std::nullopt;
        const gp_Pnt2d at = uv(t[k]), b = uv(t[(k + 1) % 3]), c = uv(t[(k + 2) % 3]);
        const auto here = partials(at.X(), at.Y());
        if (!here) return std::nullopt;
        const double mid_u = (b.X() + c.X()) / 2, mid_v = (b.Y() + c.Y()) / 2;
        const double step_u = here->u_collapsed() ? 1.0 : kInset;
        const double step_v = here->v_collapsed() ? 1.0 : kInset;
        const auto inside =
            partials(at.X() + (mid_u - at.X()) * step_u, at.Y() + (mid_v - at.Y()) * step_v);
        return inside ? normal_of(*inside) : std::nullopt;
    }

    void blend_missing(std::vector<std::optional<gp_Vec>>& found) const {
        std::vector<gp_Vec> blend(points_.size(), gp_Vec(0, 0, 0));
        for (const Corners& t : triangles_) {
            const auto flat = unit(facet(t), 0.0);
            if (!flat) continue;
            for (int k = 0; k < 3; ++k) {
                if (found[t[k]]) continue;
                const auto inside = normal_inside(t, k);
                const gp_Vec to_b(points_[t[k]], points_[t[(k + 1) % 3]]);
                const gp_Vec to_c(points_[t[k]], points_[t[(k + 2) % 3]]);
                const double angle = std::atan2(to_b.Crossed(to_c).Magnitude(), to_b.Dot(to_c));
                blend[t[k]] += (inside && inside->Dot(*flat) > 0.0 ? *inside : *flat) * angle;
            }
        }
        for (std::size_t i = 0; i < found.size(); ++i) {
            if (!found[i]) found[i] = unit(blend[i], 1e-9);
        }
    }

    // A node still without a normal touches no triangle that has area, or its surroundings
    // cancel out: no pixel depends on it, but MESH1 needs a finite unit vector.
    std::vector<gp_Vec> finish(const std::vector<std::optional<gp_Vec>>& found) const {
        std::optional<gp_Vec> face_mean;
        std::vector<gp_Vec> out;
        out.reserve(found.size());
        for (std::size_t i = 0; i < found.size(); ++i) {
            if (found[i]) {
                out.push_back(*found[i]);
                continue;
            }
            if (!face_mean) face_mean = mean_facet();
            out.push_back(unit(facet_sum_[i], 0.0).value_or(*face_mean));
        }
        return out;
    }

    gp_Vec mean_facet() const {
        gp_Vec sum(0, 0, 0), largest(0, 0, 0);
        for (const Corners& t : triangles_) {
            const gp_Vec normal = facet(t);
            sum += normal;
            if (normal.SquareMagnitude() > largest.SquareMagnitude()) largest = normal;
        }
        const auto mean = unit(sum, 1e-12);
        if (mean) return *mean;
        // Nothing in this face has area: any finite direction is as true as another.
        return unit(largest, 0.0).value_or(gp_Vec(0, 0, 1));
    }

    const Handle(Poly_Triangulation)& mesh_;
    const std::vector<gp_Pnt>& points_;
    BRepAdaptor_Surface surface_;
    bool reversed_;
    bool planar_ = false;
    bool creased_ = false;
    std::vector<Corners> triangles_;
    std::vector<gp_Vec> facet_sum_;
};

}  // namespace

std::vector<gp_Vec> vertex_normals(const TopoDS_Face& face,
                                   const Handle(Poly_Triangulation)& triangulation,
                                   const std::vector<gp_Pnt>& points) {
    return FaceNormals(face, triangulation, points).compute();
}

}  // namespace onecad::tess
