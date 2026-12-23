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
#include <NCollection_Array1.hxx>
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
// How near to a crease, in mm, a node counts as lying on it.
constexpr double kOnCrease = 1.0e-6;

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

// The creases of a surface across one parameter direction.
struct Creases {
    std::vector<double> at;
    double tolerance = 0.0;
    double period = 0.0;    // 0: not periodic
    bool anywhere = false;  // there is one, at an unknown place

    Creases() = default;
    // `bounds` are the ends of the smooth intervals. The first and the last are the ends of
    // the surface, not creases, unless the surface is periodic and closes on itself there.
    Creases(const NCollection_Array1<double>& bounds, double tolerance_in, double period_in)
        : tolerance(tolerance_in), period(period_in) {
        const int skip = period > 0.0 ? 0 : 1;
        for (int i = bounds.Lower() + skip; i <= bounds.Upper() - skip; ++i) at.push_back(bounds(i));
        anywhere = at.empty();
    }
    bool none() const { return at.empty() && !anywhere; }
    bool contains(double parameter) const {
        return anywhere || std::any_of(at.begin(), at.end(), [&](double crease) {
            const double away = parameter - crease;
            return std::abs(period > 0.0 ? std::remainder(away, period) : away) <= tolerance;
        });
    }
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
        read_creases();
    }

    std::vector<gp_Vec> compute() {
        std::vector<std::optional<gp_Vec>> found(points_.size());
        std::vector<std::size_t> opposed;  // the surface disagrees with the facets there
        bool singular = false;
        for (std::size_t i = 0; i < points_.size(); ++i) {
            const auto facets = unit(facet_sum_[i], 1e-12);
            if (planar_ && facets) {
                found[i] = facets;
                continue;
            }
            const auto exact = on_crease(i) ? std::nullopt : regular_normal(i);
            found[i] = exact;
            if (exact && facets && exact->Dot(*facets) <= 0.0) opposed.push_back(i);
            singular = singular || !found[i];
        }
        if (!opposed.empty()) settle(opposed, found);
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

    // The parameters where the first derivative jumps, one direction at a time: only a node
    // there has a normal per side, the rest of the face keeps its own.
    void read_creases() {
        try {
            if (surface_.UContinuity() == GeomAbs_C0) {
                NCollection_Array1<double> at(1, surface_.NbUIntervals(GeomAbs_C1) + 1);
                surface_.UIntervals(at, GeomAbs_C1);
                u_creases_ = Creases(at, surface_.UResolution(kOnCrease),
                                     surface_.IsUPeriodic() ? surface_.UPeriod() : 0.0);
            }
            if (surface_.VContinuity() == GeomAbs_C0) {
                NCollection_Array1<double> at(1, surface_.NbVIntervals(GeomAbs_C1) + 1);
                surface_.VIntervals(at, GeomAbs_C1);
                v_creases_ = Creases(at, surface_.VResolution(kOnCrease),
                                     surface_.IsVPeriodic() ? surface_.VPeriod() : 0.0);
            }
        } catch (const Standard_Failure&) {
            // A crease nobody can place could be under any node.
            u_creases_.anywhere = true;
        }
    }

    bool creased() const { return !u_creases_.none() || !v_creases_.none(); }

    bool on_crease(std::size_t node) const {
        if (!creased()) return false;
        if (!mesh_->HasUVNodes()) return true;
        const gp_Pnt2d at = uv(node);
        return u_creases_.contains(at.X()) || v_creases_.contains(at.Y());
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

    // Shading against the emitted winding is worse than a coarse normal, so the facets win.
    // Except next to a crease: there the mesher joins a node to the far side, and those facets
    // can outweigh the ones on the node's own side, which its normal is for.
    void settle(const std::vector<std::size_t>& opposed,
                std::vector<std::optional<gp_Vec>>& found) const {
        std::vector<bool> own_side(points_.size(), false);
        if (creased()) {
            for (const Corners& t : triangles_) {
                const gp_Vec flat = facet(t);
                for (const std::size_t corner : t) {
                    if (found[corner] && found[corner]->Dot(flat) > 0.0) own_side[corner] = true;
                }
            }
        }
        for (const std::size_t i : opposed) {
            if (!own_side[i]) found[i] = unit(facet_sum_[i], 1e-12);
        }
    }

    void blend_missing(std::vector<std::optional<gp_Vec>>& found) const {
        std::vector<gp_Vec> blend(points_.size(), gp_Vec(0, 0, 0));
        for (const Corners& t : triangles_) {
            // Two corners can be one point (the mesher closes an apex that way). The cross
            // product is then round-off, and exactly zero only without FMA contraction.
            const double longest = std::max(points_[t[0]].SquareDistance(points_[t[1]]),
                                            points_[t[0]].SquareDistance(points_[t[2]]));
            const auto flat = unit(facet(t), kCollapsed * longest);
            if (!flat) continue;
            for (int k = 0; k < 3; ++k) {
                if (found[t[k]]) continue;
                const auto inside = normal_inside(t, k);
                const gp_Vec to_b(points_[t[k]], points_[t[(k + 1) % 3]]);
                const gp_Vec to_c(points_[t[k]], points_[t[(k + 2) % 3]]);
                const double angle = std::atan2(to_b.Crossed(to_c).Magnitude(), to_b.Dot(to_c));
                // A sliver along a crease may face anywhere, but each side's normal is known.
                const bool usable = inside && (on_crease(t[k]) || inside->Dot(*flat) > 0.0);
                blend[t[k]] += (usable ? *inside : *flat) * angle;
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
    Creases u_creases_, v_creases_;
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
