// `g1BoundaryTangency` measures two quantities, an angle and a length, and each must be
// judged in its own unit (ONECAD-235). Before, both went into one maximum, which an
// operation with an approximated blend compared with a limit in radians, a tilted plane was
// skipped instead of measured, and a non-finite error was dropped by `std::max`.
//
// Outputs are built here by hand, so what the validator must find is known in advance and
// is not the kernel's own acceptance decision.

#include <cmath>
#include <iostream>
#include <limits>
#include <string>
#include <vector>

#include <BRepAdaptor_Curve.hxx>
#include <BRepAdaptor_Surface.hxx>
#include <BRepBuilderAPI_MakeFace.hxx>
#include <BRepFilletAPI_MakeFillet.hxx>
#include <BRepPrimAPI_MakeBox.hxx>
#include <BRep_Builder.hxx>
#include <GeomConvert.hxx>
#include <Geom_BSplineSurface.hxx>
#include <Geom_Plane.hxx>
#include <Geom_RectangularTrimmedSurface.hxx>
#include <Standard_Failure.hxx>
#include <TopExp_Explorer.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Compound.hxx>
#include <TopoDS_Edge.hxx>
#include <TopoDS_Face.hxx>
#include <TopoDS_Wire.hxx>
#include <gp_Cylinder.hxx>
#include <gp_Pln.hxx>
#include <gp_Trsf.hxx>
#include <nlohmann/json.hpp>

#include "benchmark/SemanticValidation.h"

namespace {

using nlohmann::json;
using namespace onecad::benchmark;

int g_failures = 0;

void check(bool condition, const std::string &message) {
  if (condition)
    return;
  std::cerr << "FAIL kernelbench tangency fixture: " << message << '\n';
  ++g_failures;
}

constexpr double kRadius = 2.0;

/// A box with one edge rounded at exactly `kRadius`, moved by `offset` along each axis.
TopoDS_Shape filleted_box(double offset = 0.0) {
  const TopoDS_Shape box =
      BRepPrimAPI_MakeBox(gp_Pnt(offset, offset, offset), 20.0, 16.0, 12.0).Shape();
  BRepFilletAPI_MakeFillet fillet(box);
  fillet.Add(kRadius, TopoDS::Edge(TopExp_Explorer(box, TopAbs_EDGE).Current()));
  return fillet.Shape();
}

/// A blend face OCCT would have fitted instead of built in closed form. It is not part of
/// the output: only the class and tolerance it gives the operation matter here.
TopoDS_Face approximated_blend(double tolerance) {
  const Handle(Geom_BSplineSurface) fitted = GeomConvert::SurfaceToBSplineSurface(
      new Geom_RectangularTrimmedSurface(new Geom_Plane(gp_Pln()), 0.0, 1.0, 0.0, 1.0));
  const TopoDS_Face face = BRepBuilderAPI_MakeFace(fitted, 1.0e-7).Face();
  BRep_Builder().UpdateFace(face, tolerance);
  return face;
}

std::vector<TopoDS_Face> cylinders_of(const TopoDS_Shape &shape) {
  std::vector<TopoDS_Face> out;
  for (TopExp_Explorer it(shape, TopAbs_FACE); it.More(); it.Next()) {
    const TopoDS_Face face = TopoDS::Face(it.Current());
    if (BRepAdaptor_Surface(face).GetType() == GeomAbs_Cylinder)
      out.push_back(face);
  }
  return out;
}

json verdict(const std::string &kind, const TopoDS_Shape &output, double radius,
             const std::vector<TopoDS_Face> &blends = {}) {
  Request request;
  request.benchmark_case.validators =
      json::array({{{"type", kind}, {"required", true}, {"absolute", 1.0e-6}, {"relative", 1.0e-6}}});
  AdapterResult adapter;
  adapter.success = true;
  adapter.contour_count = adapter.assigned_radius_count = 1;
  adapter.output = output;
  adapter.blend_faces = blends;
  const ValidationSummary summary =
      validate_output(request, GeneratedGeometry{}, adapter, json(), json(), radius);
  check(summary.required_pass == (summary.results[0]["status"] == "pass"),
        kind + ": a required check decides the summary");
  return summary.results[0];
}

std::string g1(const TopoDS_Shape &output, double radius,
               const std::vector<TopoDS_Face> &blends = {}) {
  return verdict("g1BoundaryTangency", output, radius, blends)["status"];
}

void valid_blends_pass() {
  check(g1(filleted_box(), kRadius) == "pass", "an exact blend passes");
  check(g1(filleted_box(), kRadius, {approximated_blend(1.0e-3)}) == "pass",
        "an exact blend passes beside an approximated one");
  check(g1(filleted_box(1.0e6), kRadius) == "pass", "an exact blend passes far from the origin");
  gp_Trsf scale;
  scale.SetScale(gp_Pnt(1.0, 2.0, 3.0), 2.5);
  check(g1(filleted_box().Moved(TopLoc_Location(scale), false), 2.5 * kRadius) == "pass",
        "a scaled blend passes at the radius it ran with");
}

/// The mixed-unit defect: 1e-3 mm of radial error against a budget of 4 * tol / r = 2e-3 RAD.
void a_length_error_is_not_judged_by_an_angle_budget() {
  const double wrong = kRadius + 1.0e-3;
  check(g1(filleted_box(), wrong) == "fail", "a 1e-3 mm radial error fails an analytic blend");
  check(g1(filleted_box(), wrong, {approximated_blend(1.0e-3)}) == "fail",
        "the same 1e-3 mm radial error fails beside an approximated blend");
}

/// Two exact pairs on one quarter cylinder, plus a pair on a second one whose plane is
/// tilted by `tilt` about the contact line's normal direction.
TopoDS_Shape quarter_cylinders(double tilt) {
  BRep_Builder builder;
  TopoDS_Compound out;
  builder.MakeCompound(out);
  for (const bool tilted : {false, true}) {
    const gp_Pnt origin(tilted ? 100.0 : 0.0, 0.0, 0.0);
    const TopoDS_Face round =
        BRepBuilderAPI_MakeFace(gp_Cylinder(gp_Ax3(origin, gp_Dir(0, 0, 1), gp_Dir(1, 0, 0)), kRadius),
                                0.0, std::acos(-1.0) / 2.0, 0.0, 10.0).Face();
    builder.Add(out, round);
    for (TopExp_Explorer it(round, TopAbs_EDGE); it.More(); it.Next()) {
      const TopoDS_Edge edge = TopoDS::Edge(it.Current());
      const BRepAdaptor_Curve curve(edge);
      if (curve.GetType() != GeomAbs_Line)
        continue;
      const gp_Pnt at = curve.Value(curve.FirstParameter());
      const gp_Vec outward(gp_Pnt(origin.X(), origin.Y(), at.Z()), at);
      const gp_Vec normal = outward.Normalized() + gp_Vec(0, 0, tilted ? std::tan(tilt) : 0.0);
      TopoDS_Wire wire;
      builder.MakeWire(wire);
      builder.Add(wire, edge.Oriented(TopAbs_FORWARD));
      TopoDS_Face flat;
      builder.MakeFace(flat, new Geom_Plane(gp_Pln(gp_Pnt(at.X(), at.Y(), 0.0), gp_Dir(normal))), 1.0e-7);
      builder.Add(flat, wire);
      builder.Add(out, flat);
    }
  }
  return out;
}

void a_tilted_support_is_measured() {
  check(g1(quarter_cylinders(0.0), kRadius) == "pass", "hand-built exact pairs pass");
  check(g1(quarter_cylinders(1.0e-5), kRadius) == "fail",
        "a support tilted by 1e-5 rad fails although two other pairs are exact");
}

void missing_or_non_finite_evidence_never_passes() {
  check(g1(BRepPrimAPI_MakeBox(1.0, 1.0, 1.0).Shape(), kRadius) != "pass", "no pair, no pass");
  check(g1(TopoDS_Shape(), kRadius) != "pass", "no output, no pass");
  for (const double radius : {std::numeric_limits<double>::quiet_NaN(),
                              std::numeric_limits<double>::infinity()}) {
    for (const char *kind : {"g1BoundaryTangency", "cylindricalRadius", "supportTangency",
                             "crossSectionProfile", "constantRadius", "radiusTolerance",
                             "tangencyTolerance", "crossSectionTolerance"}) {
      const TopoDS_Shape output = filleted_box();
      const json result = verdict(kind, output, radius, cylinders_of(output));
      check(result["status"] != "pass", std::string(kind) + ": a radius of " +
                                            std::to_string(radius) + " never passes");
    }
  }
}

void each_limit_is_inclusive_and_separate() {
  const auto judge = [](double tilt, double radial, int pairs = 2, int non_finite = 0) {
    PlaneCylinderTangency evidence;
    evidence.pairs = pairs;
    evidence.non_finite_pairs = non_finite;
    evidence.maximum_tilt_radians = tilt;
    evidence.maximum_radial_error_mm = radial;
    return passes(evidence);
  };
  const double tilt = kPlaneCylinderTiltLimitRadians, radial = kPlaneCylinderRadialLimitMm;
  check(judge(std::nextafter(tilt, 0.0), 0.0), "a tilt below its limit passes");
  check(judge(tilt, 0.0), "a tilt equal to its limit passes");
  check(!judge(std::nextafter(tilt, 1.0), 0.0), "a tilt above its limit fails");
  check(judge(0.0, std::nextafter(radial, 0.0)), "a radial error below its limit passes");
  check(judge(0.0, radial), "a radial error equal to its limit passes");
  check(!judge(0.0, std::nextafter(radial, 1.0)), "a radial error above its limit fails");
  check(!judge(0.0, 0.0, 1), "one boundary is not a blend");
  check(!judge(0.0, 0.0, 0), "zero pairs fail");
  check(!judge(0.0, 0.0, 3, 1), "one unmeasurable pair among good ones fails");
}

double metric_of(const json &result, const std::string &name, const std::string &unit) {
  for (const json &item : result["metrics"]) {
    if (item["name"] == name && item.value("unit", "") == unit)
      return item["value"];
  }
  check(false, "missing metric " + name + " in " + unit);
  return -1.0;
}

void a_failure_names_its_quantity_and_unit() {
  const json length = verdict("g1BoundaryTangency", filleted_box(), kRadius + 1.0e-3);
  check(std::abs(metric_of(length, "maximumRadialError", "mm") - 1.0e-3) < 1.0e-9,
        "the length error is reported in mm");
  check(metric_of(length, "maximumTiltRadians", "rad") <= kPlaneCylinderTiltLimitRadians,
        "a pure length error reports no tilt");
  const json angle = verdict("g1BoundaryTangency", quarter_cylinders(1.0e-5), kRadius);
  check(std::abs(metric_of(angle, "maximumTiltRadians", "rad") - 1.0e-5) < 1.0e-10,
        "the tilt is reported in rad");
  check(metric_of(angle, "maximumRadialError", "mm") <= kPlaneCylinderRadialLimitMm,
        "a pure tilt reports no length error");
}

} // namespace

int main() {
  try {
    valid_blends_pass();
    a_length_error_is_not_judged_by_an_angle_budget();
    a_tilted_support_is_measured();
    missing_or_non_finite_evidence_never_passes();
    each_limit_is_inclusive_and_separate();
    a_failure_names_its_quantity_and_unit();
  } catch (const Standard_Failure &failure) {
    check(false, std::string("OCCT failure: ") + failure.what());
  } catch (const std::exception &error) {
    check(false, std::string("exception: ") + error.what());
  }
  if (g_failures == 0)
    std::cout << "kernelbench tangency fixtures passed\n";
  return g_failures;
}
