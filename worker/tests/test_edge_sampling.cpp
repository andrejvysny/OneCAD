// test_edge_sampling.cpp — ONECAD-60: every curved edge polyline stays within its
// LOD tier's linear deflection, including where one midpoint probe sees nothing.
//
// A symmetric S-curve crosses its own chord at the parameter midpoint with equal
// end tangents, so a midpoint-only criterion accepted the chord. The oracle here is
// independent of the sampler: the tier table is restated, the curve is evaluated
// densely, and distances are measured to the EDGE_POSITIONS actually emitted.
// Lines and circles are pinned to the exact floats of the plain halving rule.
#include <algorithm>
#include <array>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <functional>
#include <string>
#include <utility>
#include <vector>

#include <BRepAdaptor_Curve.hxx>
#include <BRepBndLib.hxx>
#include <BRepBuilderAPI_MakeEdge.hxx>
#include <BRepPrimAPI_MakeBox.hxx>
#include <BRepPrimAPI_MakeCylinder.hxx>
#include <BRepPrimAPI_MakePrism.hxx>
#include <Bnd_Box.hxx>
#include <GeomAbs_CurveType.hxx>
#include <Geom_BSplineCurve.hxx>
#include <Geom_BezierCurve.hxx>
#include <Geom_Curve.hxx>
#include <Geom_OffsetCurve.hxx>
#include <Standard_Failure.hxx>
#include <TColStd_Array1OfInteger.hxx>
#include <TColStd_Array1OfReal.hxx>
#include <TColgp_Array1OfPnt.hxx>
#include <TopExp.hxx>
#include <TopTools_IndexedMapOfShape.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Edge.hxx>
#include <TopoDS_Shape.hxx>
#include <gp_Ax2.hxx>
#include <gp_Circ.hxx>
#include <gp_Pnt.hxx>
#include <gp_Vec.hxx>

#include "tess/Tessellate.h"

namespace {

int g_failures = 0;

void check(bool condition, const std::string& message) {
    if (!condition) {
        std::fprintf(stderr, "FAIL: %s\n", message.c_str());
        ++g_failures;
    }
}

constexpr double kPi = 3.14159265358979323846;
constexpr double kFloatNoise = 1e-5;  // EDGE_POSITIONS are f32

struct Tier {
    const char* name;
    double relative, minimum, maximum, angular;
};
constexpr Tier kTiers[] = {{"coarse", 0.01, 0.01, 0.5, 0.5},
                           {"medium", 0.0025, 0.002, 0.15, 0.21},
                           {"fine", 0.0005, 0.0001, 0.05, 5.0 * kPi / 180.0}};

double linear_deflection(const TopoDS_Shape& shape, const Tier& tier) {
    Bnd_Box box;
    BRepBndLib::Add(shape, box, false);
    double x0, y0, z0, x1, y1, z1;
    box.Get(x0, y0, z0, x1, y1, z1);
    const double diagonal = gp_Pnt(x0, y0, z0).Distance(gp_Pnt(x1, y1, z1));
    return std::clamp(diagonal * tier.relative, tier.minimum, tier.maximum);
}

std::uint32_t u32(const std::vector<std::uint8_t>& bytes, std::size_t offset) {
    std::uint32_t value = 0;
    std::memcpy(&value, bytes.data() + offset, sizeof(value));
    return value;
}

std::size_t section(const std::vector<std::uint8_t>& bytes, std::uint32_t type) {
    const std::size_t count = bytes[0x1E] | (bytes[0x1F] << 8);
    for (std::size_t i = 0; i < count; ++i) {
        if (u32(bytes, 64 + i * 16) == type) return u32(bytes, 64 + i * 16 + 8);
    }
    check(false, "MESH1 section " + std::to_string(type) + " is present");
    return 0;
}

using Point3f = std::array<float, 3>;

// EDGE_POSITIONS of the edge with zero-based topology ordinal.
std::vector<Point3f> polyline(const std::vector<std::uint8_t>& bytes, int ordinal) {
    const std::size_t ranges = section(bytes, 7), positions = section(bytes, 8);
    const std::uint32_t first = u32(bytes, ranges + ordinal * 8);
    std::vector<Point3f> out(u32(bytes, ranges + ordinal * 8 + 4));
    if (!out.empty()) {
        std::memcpy(out.data(), bytes.data() + positions + first * 12, out.size() * 12);
    }
    return out;
}

gp_Pnt as_point(const Point3f& p) { return gp_Pnt(p[0], p[1], p[2]); }

double segment_distance(const gp_Pnt& p, const gp_Pnt& a, const gp_Pnt& b) {
    const gp_Vec ab(a, b);
    const double length2 = ab.SquareMagnitude();
    const double t = length2 > 0 ? std::clamp(gp_Vec(a, p).Dot(ab) / length2, 0.0, 1.0) : 0.0;
    return p.Distance(a.Translated(ab.Multiplied(t)));
}

struct Fit {
    double deviation = 0.0;  // greatest distance from the curve to the polyline
    double turn = 0.0;       // greatest angle from a curve tangent to its nearest chord
};

// Walks the curve densely and compares it with the emitted polyline.
Fit fit_of(const BRepAdaptor_Curve& curve, const std::vector<Point3f>& line) {
    constexpr int kSamples = 2003;  // prime: never aligned with dyadic subdivision
    Fit worst;
    for (int i = 0; i <= kSamples; ++i) {
        const double u = curve.FirstParameter() +
                         (curve.LastParameter() - curve.FirstParameter()) * i / kSamples;
        gp_Pnt p;
        gp_Vec tangent;
        curve.D1(u, p, tangent);
        double best = 1e300;
        gp_Vec chord;
        for (std::size_t s = 1; s < line.size(); ++s) {
            const gp_Pnt a = as_point(line[s - 1]), b = as_point(line[s]);
            const double distance = segment_distance(p, a, b);
            if (distance < best) best = distance, chord = gp_Vec(a, b);
        }
        worst.deviation = std::max(worst.deviation, best);
        if (tangent.Magnitude() > 1e-9 && chord.Magnitude() > 1e-3) {
            worst.turn = std::max(worst.turn, tangent.Angle(chord));
        }
    }
    return worst;
}

TopoDS_Shape swept(const Handle(Geom_Curve)& curve) {
    return BRepPrimAPI_MakePrism(BRepBuilderAPI_MakeEdge(curve).Edge(), gp_Vec(0, 0, 5)).Shape();
}

struct Expectation {
    bool smooth = true;             // no tangent break: every tangent stays near its chord
    std::size_t max_points = 4000;  // no recursion to the depth cap
};

void check_curved(const std::string& name, const TopoDS_Shape& shape, Expectation want = {}) {
    TopTools_IndexedMapOfShape edges;
    TopExp::MapShapes(shape, TopAbs_EDGE, edges);
    for (const Tier& tier : kTiers) {
        const double lin = linear_deflection(shape, tier);
        const auto mesh = onecad::tess::tessellate_body(shape, name, tier.name, true, nullptr);
        const auto again = onecad::tess::tessellate_body(shape, name, tier.name, true, nullptr);
        const std::string tag = name + "/" + tier.name;
        check(mesh.ok, tag + ": tessellates");
        if (!mesh.ok) continue;
        check(mesh.blob == again.blob, tag + ": deterministic bytes");
        int curved = 0;
        for (int i = 1; i <= edges.Extent(); ++i) {
            const BRepAdaptor_Curve curve(TopoDS::Edge(edges(i)));
            if (curve.GetType() == GeomAbs_Line) continue;
            ++curved;
            const auto line = polyline(mesh.blob, i - 1);
            const auto [deviation, turn] = fit_of(curve, line);
            std::fprintf(stderr, "%s edge %d: %zu points, deviation %.6f of %.6f, turn %.4f\n",
                         tag.c_str(), i, line.size(), deviation, lin, turn);
            check(deviation <= lin + kFloatNoise,
                  tag + ": deviation " + std::to_string(deviation) + " exceeds " +
                      std::to_string(lin) + " with " + std::to_string(line.size()) + " points");
            if (want.smooth) {
                check(turn <= tier.angular,
                      tag + ": tangent turns " + std::to_string(turn) + " from its chord");
            }
            check(line.size() <= want.max_points, tag + ": bounded point count");
        }
        check(curved > 0, tag + ": fixture has a curved edge");
    }
}

TColgp_Array1OfPnt poles_of(const std::vector<gp_Pnt>& points) {
    TColgp_Array1OfPnt poles(1, static_cast<int>(points.size()));
    for (int i = 1; i <= poles.Length(); ++i) poles(i) = points[i - 1];
    return poles;
}

Handle(Geom_Curve) bspline(const std::vector<gp_Pnt>& points, const std::vector<double>& knots,
                           const std::vector<int>& mults, int degree, bool periodic = false,
                           const std::vector<double>& weights = {}) {
    TColStd_Array1OfReal k(1, static_cast<int>(knots.size()));
    TColStd_Array1OfInteger m(1, static_cast<int>(mults.size()));
    for (int i = 1; i <= k.Length(); ++i) k(i) = knots[i - 1], m(i) = mults[i - 1];
    if (weights.empty()) return new Geom_BSplineCurve(poles_of(points), k, m, degree, periodic);
    TColStd_Array1OfReal w(1, static_cast<int>(weights.size()));
    for (int i = 1; i <= w.Length(); ++i) w(i) = weights[i - 1];
    return new Geom_BSplineCurve(poles_of(points), w, k, m, degree, periodic);
}

void test_curves_that_defeat_a_midpoint_probe() {
    const std::vector<gp_Pnt> s{{0, 0, 0}, {10, 20, 0}, {20, -20, 0}, {30, 0, 0}};
    check_curved("symmetric_s_bspline", swept(bspline(s, {0, 1}, {4, 4}, 3)));
    check_curved("symmetric_s_bezier", swept(new Geom_BezierCurve(poles_of(s))));
    // Chordal error inside the coarse and medium budget while the tangent swings: only
    // the angular criterion can see it there.
    const std::vector<gp_Pnt> shallow{{0, 0, 0}, {.01, .02, 0}, {.02, -.02, 0}, {.03, 0, 0}};
    check_curved("shallow_s", swept(bspline(shallow, {0, 1}, {4, 4}, 3)));
    // Odd about the centre with many lobes: knots, midpoint and quarters align.
    std::vector<gp_Pnt> wave;
    std::vector<double> knots;
    std::vector<int> mults;
    for (int i = 0; i <= 18; ++i) {
        const double lobe = 6.0 * std::sin(kPi * (i - 9) / 2.25);
        wave.emplace_back(4.0 * i, lobe, 0);
    }
    for (int i = 0; i <= 16; ++i) knots.push_back(i), mults.push_back(i == 0 || i == 16 ? 4 : 1);
    check_curved("multi_span_wave", swept(bspline(wave, knots, mults, 3)));
    // One high-degree span with many inflections (no knots to help).
    std::vector<gp_Pnt> wiggle;
    for (int i = 0; i <= 11; ++i) {
        wiggle.emplace_back(5.0 * i, i == 0 || i == 11 ? 0.0 : (i % 2 == 0 ? 90.0 : -90.0), 0);
    }
    check_curved("degree_11_wiggle", swept(new Geom_BezierCurve(poles_of(wiggle))));
}

void test_other_spline_families() {
    check_curved("asymmetric_multi_inflection",
                 swept(bspline({{0, 0, 0}, {3, 9, 0}, {9, -14, 0}, {14, 11, 0}, {25, 2, 0},
                                {31, -8, 0}, {47, 5, 0}},
                               {0, 0.13, 0.4, 0.9, 1}, {4, 1, 1, 1, 4}, 3)));
    check_curved("rational_s",
                 swept(bspline({{0, 0, 0}, {10, 20, 0}, {20, -20, 0}, {30, 0, 0}}, {0, 1}, {4, 4},
                               3, false, {1, 4, 4, 1})));
    check_curved("periodic",
                 swept(bspline({{20, 0, 0}, {8, 9, 0}, {0, 22, 0}, {-9, 8, 0}, {-20, 0, 0},
                                {-8, -9, 0}, {0, -22, 0}, {9, -8, 0}},
                               {0, 1, 2, 3, 4, 5, 6, 7, 8}, {1, 1, 1, 1, 1, 1, 1, 1, 1}, 3, true)));
    // A corner inside one edge is a knot of full multiplicity. It must be a vertex
    // of the polyline, not a point the recursion chases to its depth cap.
    check_curved("cornered",
                 swept(bspline({{0, 0, 0}, {5, 6, 0}, {10, 0, 0}, {13, 9, 0}, {20, 10, 0}},
                               {0, 0.37, 1}, {3, 2, 3}, 2)),
                 {.smooth = false, .max_points = 80});
}

// Clamped uniform cubic through many poles: one knot span per pole, as imported and
// intersection curves have.
Handle(Geom_Curve) dense_cubic(const std::function<double(double)>& height) {
    constexpr int kPoles = 1200;
    std::vector<gp_Pnt> poles;
    std::vector<double> knots;
    std::vector<int> mults;
    for (int i = 0; i < kPoles; ++i) {
        const double x = 100.0 * i / (kPoles - 1);
        poles.emplace_back(x, height(x), 0);
    }
    for (int i = 0; i <= kPoles - 3; ++i) {
        knots.push_back(i);
        mults.push_back(i == 0 || i == kPoles - 3 ? 4 : 1);
    }
    return bspline(poles, knots, mults, 3);
}

// The point count follows the shape, not the knot count: every point is a segment of
// the 500,000-segment scene budget. A feature a few spans wide must still show.
void test_dense_knots() {
    check_curved("dense_smooth",
                 swept(dense_cubic([](double x) { return 2.0 * std::sin(0.03 * x); })),
                 {.max_points = 40});
    check_curved("dense_local_bump", swept(dense_cubic([](double x) {
                     const double d = (x - 61.7) / 0.5;
                     return 2.0 * std::exp(-d * d);
                 })),
                 {.max_points = 200});
}

// Height prod (x - k/8)^2, k = 0..8: touches its chord tangentially at every eighth, so
// seven evenly spaced probes read a straight line. An offset of it does the same.
void test_offset_of_a_high_degree_curve() {
    std::vector<double> c{1.0};  // power basis, low order first
    for (int k = 0; k <= 8; ++k) {
        for (int twice = 0; twice < 2; ++twice) {
            std::vector<double> next(c.size() + 1, 0.0);
            for (std::size_t i = 0; i < c.size(); ++i) {
                next[i + 1] += c[i];
                next[i] -= c[i] * k / 8.0;
            }
            c = next;
        }
    }
    double peak = 0.0;
    for (int i = 0; i <= 1000; ++i) {
        double value = 1.0;
        for (int k = 0; k <= 8; ++k) value *= (i / 1000.0 - k / 8.0) * (i / 1000.0 - k / 8.0);
        peak = std::max(peak, value);
    }
    const auto choose = [](int n, int k) {
        return std::exp(std::lgamma(n + 1) - std::lgamma(k + 1) - std::lgamma(n - k + 1));
    };
    const int degree = static_cast<int>(c.size()) - 1;
    std::vector<gp_Pnt> poles;
    for (int j = 0; j <= degree; ++j) {
        double b = 0.0;
        for (int i = 0; i <= j; ++i) b += choose(j, i) / choose(degree, i) * c[i];
        poles.emplace_back(100.0 * j / degree, 3.0 * b / peak, 0);
    }
    const Handle(Geom_Curve) basis = new Geom_BezierCurve(poles_of(poles));
    check_curved("dyadic_tangencies", swept(basis));
    check_curved("offset_dyadic_tangencies",
                 swept(new Geom_OffsetCurve(basis, 0.5, gp_Dir(0, 0, 1))));
}

std::uint64_t fnv(const std::vector<std::uint8_t>& bytes) {
    std::uint64_t hash = 1469598103934665603ULL;
    for (const std::uint8_t b : bytes) hash = (hash ^ b) * 1099511628211ULL;
    return hash;
}

// The plain halving rule lines and circles have always used, restated: a circle
// needs no other probe because its sagitta peaks at the parameter midpoint.
std::vector<Point3f> halved(const BRepAdaptor_Curve& curve, double lin, double angular) {
    const auto emit = [](const gp_Pnt& p) {
        return Point3f{static_cast<float>(p.X()), static_cast<float>(p.Y()),
                       static_cast<float>(p.Z())};
    };
    std::vector<Point3f> out{emit(curve.Value(curve.FirstParameter()))};
    if (curve.GetType() == GeomAbs_Line) {
        out.push_back(emit(curve.Value(curve.LastParameter())));
        return out;
    }
    const double radius = curve.Circle().Radius();
    std::function<void(double, double)> split = [&](double a, double b) {
        const double sweep = b - a, tangent_turn = std::acos(std::cos(sweep));
        const double sagitta = sweep >= 2.0 * kPi - 1e-9 ? 2.0 * radius
                                                         : radius * (1.0 - std::cos(sweep / 2.0));
        if (sagitta > lin || tangent_turn > angular) {
            split(a, (a + b) * 0.5);
            split((a + b) * 0.5, b);
            return;
        }
        out.push_back(emit(curve.Value(b)));
    };
    split(curve.FirstParameter(), curve.LastParameter());
    return out;
}

void test_lines_and_circles_are_unchanged() {
    const gp_Circ circle(gp_Ax2(gp_Pnt(3, -2, 1), gp_Dir(0, 0, 1)), 7.5);
    const std::vector<std::pair<std::string, TopoDS_Shape>> shapes{
        {"box", BRepPrimAPI_MakeBox(10, 15, 20).Shape()},
        {"cylinder", BRepPrimAPI_MakeCylinder(10, 20).Shape()},
        {"arc", BRepPrimAPI_MakePrism(BRepBuilderAPI_MakeEdge(circle, 0.3, 2.9).Edge(),
                                      gp_Vec(0, 0, 5)).Shape()}};
    for (const auto& [name, shape] : shapes) {
        TopTools_IndexedMapOfShape edges;
        TopExp::MapShapes(shape, TopAbs_EDGE, edges);
        for (const Tier& tier : kTiers) {
            const auto mesh = onecad::tess::tessellate_body(shape, name, tier.name, true, nullptr);
            check(mesh.ok, name + ": tessellates");
            if (!mesh.ok) continue;
            std::fprintf(stderr, "PIN %s/%s fnv=%016llx bytes=%zu\n", name.c_str(), tier.name,
                         static_cast<unsigned long long>(fnv(mesh.blob)), mesh.blob.size());
            for (int i = 1; i <= edges.Extent(); ++i) {
                const BRepAdaptor_Curve curve(TopoDS::Edge(edges(i)));
                const auto want = halved(curve, linear_deflection(shape, tier), tier.angular);
                check(polyline(mesh.blob, i - 1) == want,
                      name + "/" + tier.name + ": edge " + std::to_string(i) +
                          " keeps its exact points");
            }
        }
    }
}

}  // namespace

int main() {
    try {
        test_curves_that_defeat_a_midpoint_probe();
        test_other_spline_families();
        test_dense_knots();
        test_offset_of_a_high_degree_curve();
        test_lines_and_circles_are_unchanged();
    } catch (const Standard_Failure& failure) {
        check(false, std::string("OCCT exception ") + failure.GetMessageString());
    }
    if (g_failures == 0) std::fprintf(stderr, "edge_sampling: OK\n");
    return g_failures == 0 ? 0 : 1;
}
