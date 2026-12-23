// test_surface_normals.cpp — ONECAD-61: MESH1 vertex normals follow the surface, not the
// facets around the vertex.
//
// The oracle never asks OCCT for a normal: each fixture's outward normal is written down
// from the vertex POSITION and the known axis and radii. Every fixture also checks that
// positions and indices equal `tessellate_raw`'s, which shares the mesher but no normal code.
// No test framework: exit code == failure count.
#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <functional>
#include <string>
#include <utility>
#include <vector>

#include <BRepAdaptor_Surface.hxx>
#include <BRepAlgoAPI_Cut.hxx>
#include <BRepPrimAPI_MakeBox.hxx>
#include <BRepPrimAPI_MakeCone.hxx>
#include <BRepPrimAPI_MakeCylinder.hxx>
#include <BRepPrimAPI_MakePrism.hxx>
#include <BRepPrimAPI_MakeSphere.hxx>
#include <BRepPrimAPI_MakeTorus.hxx>
#include <BRepBuilderAPI_MakeEdge.hxx>
#include <BRepBuilderAPI_MakeFace.hxx>
#include <BRepBuilderAPI_NurbsConvert.hxx>
#include <BRep_Tool.hxx>
#include <GeomConvert.hxx>
#include <Geom_BSplineCurve.hxx>
#include <Geom_BSplineSurface.hxx>
#include <Geom_RectangularTrimmedSurface.hxx>
#include <NCollection_Array1.hxx>
#include <Poly_Triangle.hxx>
#include <Poly_Triangulation.hxx>
#include <TopExp.hxx>
#include <TopLoc_Location.hxx>
#include <TopTools_IndexedMapOfShape.hxx>
#include <TopoDS.hxx>
#include <gp_Ax1.hxx>
#include <gp_Ax2.hxx>
#include <gp_Ax3.hxx>
#include <gp_Cylinder.hxx>
#include <gp_Pln.hxx>
#include <gp_Pnt.hxx>
#include <gp_Pnt2d.hxx>
#include <gp_Trsf.hxx>
#include <gp_Vec.hxx>

#include "tess/SurfaceNormals.h"
#include "tess/Tessellate.h"

namespace {

int g_failures = 0;

void check(bool condition, const std::string& message) {
    if (condition) return;
    std::fprintf(stderr, "FAIL: %s\n", message.c_str());
    ++g_failures;
}

// Radians. Positions and normals are f32, so a point 100 mm out on a 5 mm radius already
// carries about 1e-6 rad; the facet average this replaces is off by 1e-2 and more.
constexpr double kAngularTolerance = 1.0e-4;

std::uint32_t u32(const std::vector<std::uint8_t>& b, std::size_t at) {
    std::uint32_t v = 0;
    std::memcpy(&v, b.data() + at, 4);
    return v;
}

struct Mesh {
    std::vector<float> positions, normals;
    std::vector<std::uint32_t> indices;
    std::vector<std::pair<std::uint32_t, std::uint32_t>> faces;  // first triangle, count
};

template <typename T>
std::vector<T> section(const std::vector<std::uint8_t>& b, std::uint32_t type) {
    const std::uint32_t count = b[0x1E] | (b[0x1F] << 8);
    for (std::uint32_t i = 0; i < count; ++i) {
        const std::size_t entry = 64 + i * 16U;
        if (u32(b, entry) != type) continue;
        std::vector<T> out(u32(b, entry + 12) / sizeof(T));
        std::memcpy(out.data(), b.data() + u32(b, entry + 8), out.size() * sizeof(T));
        return out;
    }
    return {};
}

Mesh read(const std::vector<std::uint8_t>& blob) {
    Mesh m{section<float>(blob, 1), section<float>(blob, 2), section<std::uint32_t>(blob, 3), {}};
    const auto ranges = section<std::uint32_t>(blob, 4);
    for (std::size_t i = 0; i + 1 < ranges.size(); i += 2) m.faces.emplace_back(ranges[i], ranges[i + 1]);
    return m;
}

gp_Pnt point(const std::vector<float>& v, std::uint32_t i) { return {v[3 * i], v[3 * i + 1], v[3 * i + 2]}; }
gp_Vec vec(const std::vector<float>& v, std::uint32_t i) { return {v[3 * i], v[3 * i + 1], v[3 * i + 2]}; }

using Oracle = std::function<gp_Vec(const gp_Pnt&)>;  // outward; zero where undefined

struct Fixture {
    std::string name;
    TopoDS_Shape shape;
    GeomAbs_SurfaceType type;  // the faces the oracle describes
    Oracle outward;            // in the fixture's own frame
    gp_Trsf placement;         // own frame to body space
};

double angle(const gp_Vec& a, const gp_Vec& b) {
    return std::atan2(a.Crossed(b).Magnitude(), a.Dot(b));
}

// Every vertex normal of every face is unit length and on the outer side of each of its
// triangles, whatever the surface.
void check_winding(const Mesh& m, const std::string& what) {
    int bad_length = 0, against_winding = 0;
    for (std::size_t t = 0; t < m.indices.size() / 3; ++t) {
        const std::uint32_t* corner = &m.indices[3 * t];
        const gp_Pnt a = point(m.positions, corner[0]);
        const gp_Vec facet = gp_Vec(a, point(m.positions, corner[1]))
                                 .Crossed(gp_Vec(a, point(m.positions, corner[2])));
        if (facet.Magnitude() < 1e-9) continue;
        for (int k = 0; k < 3; ++k) {
            const gp_Vec n = vec(m.normals, corner[k]);
            if (!(std::abs(n.Magnitude() - 1.0) < 1e-5)) ++bad_length;
            if (!(n.Dot(facet) > 0.0)) ++against_winding;
        }
    }
    check(bad_length == 0, what + ": " + std::to_string(bad_length) + " corners without a unit normal");
    check(against_winding == 0,
          what + ": " + std::to_string(against_winding) + " corner normals oppose their triangle");
}

void check_geometry_unchanged(const Mesh& m, const TopoDS_Shape& shape, const std::string& lod,
                              const std::string& what) {
    const auto raw = onecad::tess::tessellate_raw(shape, lod);
    check(raw.ok && raw.positions == m.positions && raw.indices == m.indices,
          what + ": positions and indices equal the raw mesh");
}

void check_fixture(const Fixture& f, const std::string& lod) {
    const std::string what = f.name + "/" + lod;
    const auto body = onecad::tess::tessellate_body(f.shape, "b", lod, false, nullptr);
    check(body.ok, what + ": meshes");
    if (!body.ok) return;
    const Mesh m = read(body.blob);
    check_geometry_unchanged(m, f.shape, lod, what);
    check_winding(m, what);
    TopTools_IndexedMapOfShape faces;
    TopExp::MapShapes(f.shape, TopAbs_FACE, faces);
    const gp_Trsf to_own = f.placement.Inverted();
    double worst = 0.0;
    std::size_t measured = 0, undefined = 0;
    for (int i = 1; i <= faces.Extent(); ++i) {
        if (BRepAdaptor_Surface(TopoDS::Face(faces(i))).GetType() != f.type) continue;
        const auto [first, count] = m.faces[static_cast<std::size_t>(i - 1)];
        for (std::uint32_t c = 3 * first; c < 3 * (first + count); ++c) {
            const gp_Vec expected = f.outward(point(m.positions, m.indices[c]).Transformed(to_own));
            if (expected.Magnitude() < 1e-9) {
                ++undefined;
                continue;
            }
            worst = std::max(worst, angle(vec(m.normals, m.indices[c]), expected.Transformed(f.placement)));
            ++measured;
        }
    }
    std::fprintf(stderr, "%s: worst %.3e rad over %zu corners (%zu undefined)\n", what.c_str(), worst,
                 measured, undefined);
    check(measured > 0, what + ": the oracle measured something");
    check(worst <= kAngularTolerance, what + ": normals match the analytic outward normal");
}

// ── oracles, axis = Z through the origin ────────────────────────────────────────────
gp_Vec radial(const gp_Pnt& p) { return {p.X(), p.Y(), 0.0}; }
gp_Vec inward_radial(const gp_Pnt& p) { return {-p.X(), -p.Y(), 0.0}; }
gp_Vec from_centre(const gp_Pnt& p) { return {p.X(), p.Y(), p.Z()}; }

// Cone of base radius `r1` at z = 0 and top radius `r2` at z = `h`.
Oracle cone(double r1, double r2, double h) {
    return [=](const gp_Pnt& p) {
        const double r = std::hypot(p.X(), p.Y());
        if (r < 1e-4) return gp_Vec(0, 0, 0);  // the apex has no single normal
        return gp_Vec(p.X() / r * h, p.Y() / r * h, r1 - r2);
    };
}

Oracle torus(double major) {
    return [=](const gp_Pnt& p) {
        const double r = std::hypot(p.X(), p.Y());
        return gp_Vec(p.X() * (1.0 - major / r), p.Y() * (1.0 - major / r), p.Z());
    };
}

std::vector<Fixture> fixtures() {
    gp_Trsf place, turn;
    turn.SetRotation(gp_Ax1(gp_Pnt(3, -7, 11), gp_Dir(1, 2, 3)), 0.731);
    place.SetTranslation(gp_Vec(40, -60, 25));
    place = place * turn;
    const gp_Trsf none;
    const TopoDS_Shape cylinder = BRepPrimAPI_MakeCylinder(5, 20).Shape();
    const TopoDS_Shape frustum = BRepPrimAPI_MakeCone(8, 3, 10).Shape();
    const TopoDS_Shape pointed = BRepPrimAPI_MakeCone(6, 0, 9).Shape();
    const TopoDS_Shape sphere = BRepPrimAPI_MakeSphere(7).Shape();
    const TopoDS_Shape ring = BRepPrimAPI_MakeTorus(12, 4).Shape();
    const TopoDS_Shape bore =
        BRepAlgoAPI_Cut(BRepPrimAPI_MakeBox(gp_Pnt(-10, -10, 0), 20, 20, 20).Shape(),
                        BRepPrimAPI_MakeCylinder(gp_Ax2(gp_Pnt(0, 0, -5), gp_Dir(0, 0, 1)), 4, 30).Shape())
            .Shape();
    const TopoDS_Shape nurbs =
        BRepBuilderAPI_NurbsConvert(BRepBuilderAPI_MakeFace(gp_Cylinder(gp_Ax3(), 5.0), 0.0,
                                                            2.0 * std::acos(-1.0), 0.0, 20.0).Face())
            .Shape();
    std::vector<Fixture> out{
        {"cylinder", cylinder, GeomAbs_Cylinder, radial, none},
        {"frustum", frustum, GeomAbs_Cone, cone(8, 3, 10), none},
        {"pointed_cone", pointed, GeomAbs_Cone, cone(6, 0, 9), none},
        {"sphere", sphere, GeomAbs_Sphere, from_centre, none},
        {"torus", ring, GeomAbs_Torus, torus(12), none},
        {"bore", bore, GeomAbs_Cylinder, inward_radial, none},
        // Its knots are C0 in the parameter although the surface is smooth, seam included.
        {"nurbs_cylinder", nurbs, GeomAbs_BSplineSurface, radial, none},
    };
    const std::size_t count = out.size();
    for (std::size_t i = 0; i < count; ++i) {
        Fixture moved = out[i];
        moved.name += "_located";
        moved.shape = moved.shape.Moved(TopLoc_Location(place));
        moved.placement = place;
        out.push_back(moved);
        Fixture reversed = out[i];
        reversed.name += "_reversed";
        reversed.shape = reversed.shape.Reversed();
        const Oracle outward = out[i].outward;
        reversed.outward = [outward](const gp_Pnt& p) { return outward(p).Reversed(); };
        out.push_back(reversed);
    }
    return out;
}

// An apex has no single normal: each apex vertex must stay on the outer side of the cone,
// between the generators it joins, and never be a constant that ignores the cone's axis.
void test_apex() {
    gp_Trsf tilt;
    tilt.SetRotation(gp_Ax1(gp_Pnt(0, 0, 0), gp_Dir(1, 0, 0)), 2.5);
    const TopoDS_Shape shape = BRepPrimAPI_MakeCone(6, 0, 9).Shape().Moved(TopLoc_Location(tilt));
    const gp_Vec axis = gp_Vec(0, 0, 1).Transformed(tilt);
    const gp_Pnt apex = gp_Pnt(0, 0, 9).Transformed(tilt);
    for (const char* lod : {"coarse", "medium", "fine"}) {
        const Mesh m = read(onecad::tess::tessellate_body(shape, "b", lod, false, nullptr).blob);
        std::size_t seen = 0;
        for (std::uint32_t v = 0; v < m.positions.size() / 3; ++v) {
            if (point(m.positions, v).Distance(apex) > 1e-5) continue;
            ++seen;
            const gp_Vec n = vec(m.normals, v);
            // A generator normal makes atan(6/9) with the plane normal to the axis.
            check(n.Dot(axis) >= 6.0 / std::hypot(6.0, 9.0) - 1e-3,
                  std::string("apex/") + lod + ": normal points outward along the axis side, got " +
                      std::to_string(n.Dot(axis)));
        }
        check(seen > 0, std::string("apex/") + lod + ": the apex is a mesh vertex");
    }
}

// A hand-made mesh over the grid `us` x `vs` of a face's surface: the mesher only comes
// close to a crease, and never leaves a node unused, so these cases need their own nodes.
struct Grid {
    Handle(Poly_Triangulation) mesh;
    std::vector<gp_Pnt> points;
};

Grid grid(const TopoDS_Face& face, const std::vector<double>& us, const std::vector<double>& vs,
          int unused_nodes, bool with_uv) {
    const BRepAdaptor_Surface surface(face, false);
    const int nu = static_cast<int>(us.size()), nv = static_cast<int>(vs.size());
    Grid g;
    g.mesh = new Poly_Triangulation(nu * nv + unused_nodes, 2 * (nu - 1) * (nv - 1), with_uv);
    const auto add = [&](double u, double v) {
        g.points.push_back(surface.Value(u, v));
        const int node = static_cast<int>(g.points.size());
        g.mesh->SetNode(node, g.points.back());
        if (with_uv) g.mesh->SetUVNode(node, gp_Pnt2d(u, v));
    };
    for (const double v : vs) {
        for (const double u : us) add(u, v);
    }
    for (int i = 0; i < unused_nodes; ++i) add(us.front(), vs.front());
    int triangle = 0;
    for (int j = 0; j + 1 < nv; ++j) {
        for (int i = 1; i < nu; ++i) {
            const int a = j * nu + i;
            g.mesh->SetTriangle(++triangle, Poly_Triangle(a, a + 1, a + nu + 1));
            g.mesh->SetTriangle(++triangle, Poly_Triangle(a, a + nu + 1, a + nu));
        }
    }
    return g;
}

TopoDS_Face first_face(const TopoDS_Shape& shape) {
    TopTools_IndexedMapOfShape faces;
    TopExp::MapShapes(shape, TopAbs_FACE, faces);
    return TopoDS::Face(faces(1));
}

// A crease inside ONE face (degree 1 spline profile): D1 at the crease belongs to one side
// only, so its nodes keep a blend of both sides instead of silently taking either.
void test_crease_inside_a_face_is_blended() {
    NCollection_Array1<gp_Pnt> poles(1, 3);
    poles(1) = gp_Pnt(-10, 0, 0);
    poles(2) = gp_Pnt(0, 4, 0);
    poles(3) = gp_Pnt(10, 0, 0);
    NCollection_Array1<double> knots(1, 3);
    NCollection_Array1<int> mults(1, 3);
    for (int i = 1; i <= 3; ++i) {
        knots(i) = i;
        mults(i) = i == 2 ? 1 : 2;
    }
    const Handle(Geom_BSplineCurve) roof = new Geom_BSplineCurve(poles, knots, mults, 1);
    const TopoDS_Face face = first_face(
        BRepPrimAPI_MakePrism(BRepBuilderAPI_MakeEdge(roof).Edge(), gp_Vec(0, 0, 10)).Shape());
    const Grid g = grid(face, {1.0, 2.0, 3.0}, {-10.0, -5.0, 0.0}, 0, true);
    const auto normals = onecad::tess::vertex_normals(face, g.mesh, g.points);
    const double slope = 4.0 / std::hypot(4.0, 10.0);  // |x| of either slope's normal
    for (std::size_t i = 0; i < normals.size(); ++i) {
        const double x = std::abs(normals[i].X());
        const std::string got = ", got |x| " + std::to_string(x);
        if (i % 3 == 1) {
            check(x < 0.5 * slope, "crease: a crease node blends both slopes" + got);
        } else {
            check(std::abs(x - slope) < 1e-6, "crease: a slope node keeps its slope's normal" + got);
        }
    }
}

// The mesher closes a cone with triangles that have two corners AT the apex. Whether their
// cross product is exactly zero depends on the build (FMA contraction), so the round-off is
// written down here: such a triangle has no say in the normal of its corners.
void test_apex_ignores_round_off_triangles() {
    const TopoDS_Face face = first_face(BRepPrimAPI_MakeCone(6, 0, 9).Shape());
    const double slant = std::hypot(6.0, 9.0);
    const std::vector<double> us{0.0, 0.5, 1.0, 1.5, 2.0};
    for (const double noise : {0.0, 1e-16, -1e-16, 1e-15, -1e-15}) {
        Grid g = grid(face, us, {0.0, slant / 2, slant}, 0, true);
        const std::size_t row = 2 * us.size();
        for (std::size_t i = 0; i < us.size(); ++i) {
            const double away = noise * static_cast<double>(i);
            g.points[row + i] = gp_Pnt(-std::sin(us[i]) * away, std::cos(us[i]) * away, 9.0);
        }
        const auto normals = onecad::tess::vertex_normals(face, g.mesh, g.points);
        // Apex node i closes one triangle with area, over us[i - 1]..us[i]; node 0 closes none.
        for (std::size_t i = 1; i < us.size(); ++i) {
            const double u = (us[i - 1] + us[i]) / 2;
            const gp_Vec generator(std::cos(u) * 9.0, std::sin(u) * 9.0, 6.0);
            const double off = angle(normals[row + i], generator);
            check(off <= kAngularTolerance, "apex round-off " + std::to_string(noise * 1e15) +
                                                "e-15: node " + std::to_string(i) + " is " +
                                                std::to_string(off) + " rad off its generator");
        }
    }
}

// The same kind of crease through the real mesher, which leaves slivers next to it. Only a
// node ON the crease lacks a normal of its own; every other one has its segment's.
void test_meshed_creases(bool along_v) {
    const std::vector<gp_Pnt> corners{{0, 0, 0}, {6, 0, 2}, {3, 0, 5}, {7, 0, 8}, {0, 0, 10}};
    const int count = static_cast<int>(corners.size());
    NCollection_Array1<gp_Pnt> poles(1, count);
    NCollection_Array1<double> knots(1, count);
    NCollection_Array1<int> mults(1, count);
    for (int i = 1; i <= count; ++i) {
        poles(i) = corners[static_cast<std::size_t>(i - 1)];
        knots(i) = i;
        mults(i) = i == 1 || i == count ? 2 : 1;
    }
    const Handle(Geom_BSplineCurve) zigzag = new Geom_BSplineCurve(poles, knots, mults, 1);
    TopoDS_Face face =
        first_face(BRepPrimAPI_MakePrism(BRepBuilderAPI_MakeEdge(zigzag).Edge(), gp_Vec(0, 20, 0)).Shape());
    if (along_v) {
        const Handle(Geom_BSplineSurface) swapped = GeomConvert::SurfaceToBSplineSurface(
            new Geom_RectangularTrimmedSurface(BRep_Tool::Surface(face), 1.0, double(count), 0.0, 20.0));
        swapped->ExchangeUV();
        face = BRepBuilderAPI_MakeFace(swapped, 1e-7).Face();
    }
    // (distance to the profile's segment, its unit normal up to sign)
    const auto segment = [&](std::size_t i, const gp_Pnt& p) {
        const gp_Vec along(corners[i], corners[i + 1]);
        const gp_Vec from(corners[i], gp_Pnt(p.X(), 0, p.Z()));
        const double at = std::clamp(from.Dot(along) / along.SquareMagnitude(), 0.0, 1.0);
        return std::pair{(from - along * at).Magnitude(), gp_Vec(0, 1, 0).Crossed(along).Normalized()};
    };
    for (const char* lod : {"coarse", "medium", "fine"}) {
        const std::string what = std::string("meshed crease/") + (along_v ? "v/" : "u/") + lod;
        const auto body = onecad::tess::tessellate_body(face, "b", lod, false, nullptr);
        check(body.ok, what + ": meshes");
        if (!body.ok) continue;
        const Mesh m = read(body.blob);
        double worst = 0.0, sideways = 0.0, sign = 0.0;
        int measured = 0, bad = 0, on_crease = 0, outside = 0;
        for (std::uint32_t v = 0; v < m.positions.size() / 3; ++v) {
            const gp_Pnt p = point(m.positions, v);
            const gp_Vec n = vec(m.normals, v);
            sideways = std::max(sideways, std::abs(n.Y()));
            std::size_t nearest = 0;
            for (std::size_t i = 1; i + 1 < corners.size(); ++i) {
                if (segment(i, p).first < segment(nearest, p).first) nearest = i;
            }
            std::size_t crease = 0;  // an inner corner of the profile
            for (std::size_t i = 1; i + 1 < corners.size(); ++i) {
                if (gp_Pnt(p.X(), 0, p.Z()).Distance(corners[i]) < 1e-3) crease = i;
            }
            if (crease != 0) {
                // Somewhere between its two sides, never beyond either.
                ++on_crease;
                const gp_Vec a = segment(crease - 1, p).second, b = segment(crease, p).second;
                if (std::min(std::abs(n.Dot(a)), std::abs(n.Dot(b))) < a.Dot(b) - 1e-4) ++outside;
                continue;
            }
            const gp_Vec exact = segment(nearest, p).second;
            if (sign == 0.0) sign = n.Dot(exact) > 0.0 ? 1.0 : -1.0;
            const double off = angle(n, exact * sign);
            worst = std::max(worst, off);
            if (off > 0.0873) ++bad;
            ++measured;
        }
        std::fprintf(stderr, "%s: %d nodes, %d over 5 degrees, worst %.3e rad; %d on a crease, %d outside; |ny| %.3e\n",
                     what.c_str(), measured, bad, worst, on_crease, outside, sideways);
        check(measured > 0 && on_crease > 0, what + ": nodes on and off the creases");
        check(worst <= kAngularTolerance, what + ": a node off the crease keeps its exact normal");
        check(outside == 0, what + ": a crease node's normal lies between its two sides");
        check(sideways <= kAngularTolerance, what + ": no normal leaves the profile's plane");
    }
}

// A node no triangle uses, and a mesh without (u,v), still get a finite unit normal that
// belongs to the face. The face looks along -Y, so a constant +Z would show.
void test_missing_evidence() {
    gp_Trsf tilt;
    tilt.SetRotation(gp_Ax1(gp_Pnt(0, 0, 0), gp_Dir(1, 0, 0)), std::acos(-1.0) / 2);
    const TopoDS_Shape boxed = BRepPrimAPI_MakeBox(3, 5, 7).Shape().Moved(TopLoc_Location(tilt));
    TopTools_IndexedMapOfShape faces;
    TopExp::MapShapes(boxed, TopAbs_FACE, faces);
    int looked = 0;
    for (int i = 1; i <= faces.Extent(); ++i) {
        const TopoDS_Face face = TopoDS::Face(faces(i));
        const gp_Vec axis(BRepAdaptor_Surface(face).Plane().Axis().Direction());
        if (std::abs(axis.Y()) < 0.99) continue;
        ++looked;
        for (const bool with_uv : {true, false}) {
            const Grid g = grid(face, {0.0, 1.0}, {0.0, 1.0}, 1, with_uv);
            for (const gp_Vec& n : onecad::tess::vertex_normals(face, g.mesh, g.points)) {
                check(std::abs(std::abs(n.Y()) - 1.0) < 1e-9,
                      std::string("missing evidence: ") + (with_uv ? "with" : "without") +
                          " uv, normal lies along the face axis");
            }
        }
    }
    check(looked == 2, "missing evidence: both end faces found");

    const TopoDS_Face side = first_face(BRepPrimAPI_MakeCylinder(5, 20).Shape());
    const Grid g = grid(side, {0.0, 0.3, 0.6}, {0.0, 10.0}, 0, false);
    const auto normals = onecad::tess::vertex_normals(side, g.mesh, g.points);
    for (std::size_t i = 0; i < normals.size(); ++i) {
        check(angle(normals[i], radial(g.points[i])) < 0.16,
              "missing evidence: a cylinder without uv falls back to its facets");
    }
}

void test_planar_body_is_exact() {
    const Mesh m = read(onecad::tess::tessellate_body(BRepPrimAPI_MakeBox(3, 5, 7).Shape(), "b", "coarse",
                                                      false, nullptr).blob);
    for (std::uint32_t v = 0; v < m.normals.size() / 3; ++v) {
        const gp_Vec n = vec(m.normals, v);
        check(std::abs(n.X()) + std::abs(n.Y()) + std::abs(n.Z()) == 1.0, "box: axis normals stay exact");
    }
}

}  // namespace

int main() {
    for (const Fixture& f : fixtures()) {
        for (const char* lod : {"coarse", "medium", "fine"}) check_fixture(f, lod);
    }
    test_apex();
    test_apex_ignores_round_off_triangles();
    test_crease_inside_a_face_is_blended();
    for (const bool along_v : {false, true}) test_meshed_creases(along_v);
    test_missing_evidence();
    test_planar_body_is_exact();
    if (g_failures == 0) std::fprintf(stderr, "surface_normals: OK\n");
    return g_failures;
}
