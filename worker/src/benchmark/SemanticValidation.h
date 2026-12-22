#pragma once

#include <nlohmann/json_fwd.hpp>

#include "benchmark/Types.h"

namespace onecad::benchmark {

struct ValidationSummary {
  nlohmann::json results;
  bool required_pass = false;
  bool publication_valid = false;
};

/// `effective_radius` is the radius the operation actually ran with, which is
/// NOT the case's declared radius for the `scaled` and `parameterEpsilon`
/// metamorphs (see `Execution.cpp`). Validating a blend against the declared
/// value there measures the wrong shape and reports a false red.
ValidationSummary validate_output(const Request &request,
                                  const GeneratedGeometry &geometry,
                                  const AdapterResult &adapter,
                                  const nlohmann::json &audit,
                                  const nlohmann::json &input_audit,
                                  double effective_radius);

/// What `g1BoundaryTangency` measures over every cylinder/plane pair of an output: how far
/// the plane is from parallel to the cylinder's axis, and how far its distance from that
/// axis is from the radius. Two units, never one maximum (ONECAD-235).
struct PlaneCylinderTangency {
  int pairs = 0;
  /// Pairs with a value that is not a number, or a tilted plane whose edge cannot be read.
  int unmeasurable_pairs = 0;
  double maximum_tilt_radians = 0.0;
  double maximum_radial_error_mm = 0.0;
};

/// The pairs are analytic surfaces whatever else the operation built, so both limits are
/// the exact ones: an approximated neighbour's budget does not apply to them.
inline constexpr double kPlaneCylinderTiltLimitRadians = 1.0e-7;
inline constexpr double kPlaneCylinderRadialLimitMm = 1.0e-7;

PlaneCylinderTangency measure_plane_cylinder_tangency(const TopoDS_Shape &shape,
                                                      double radius);

/// Fails on fewer than the two boundaries a blend has, and on any unmeasurable pair.
bool passes(const PlaneCylinderTangency &evidence);

} // namespace onecad::benchmark
