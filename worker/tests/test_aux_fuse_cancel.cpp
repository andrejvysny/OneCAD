// test_aux_fuse_cancel.cpp — the auxiliary fuses inside Pattern / Mirror / Hole /
// two-direction Extrude run through `checked_boolean`, so a cancel that trips
// WHILE a fuse is building is honoured (A4). In-process, real OCCT. No framework:
// exit code == failure count.
//
// The red case is a LEGACY fused LinearPattern with count = 2: one fuse and, on
// the raw-`BRepAlgoAPI_Fuse` path, no cancel poll after it, so a token tripped
// mid-fuse published a created body and answered Ok. The token cannot be mocked
// (util/Cancel.h is a plain atomic flag), so a trip thread fires a fraction of
// the way into a fuse measured uncancelled first — the pattern of
// test_boolean_multi_tool.cpp `test_cancel_mid_precombine`.
#include <algorithm>
#include <cmath>
#include <chrono>
#include <cstdio>
#include <string>
#include <thread>
#include <vector>

#include <BRepAlgoAPI_Cut.hxx>
#include <BRepPrimAPI_MakeBox.hxx>
#include <BRepPrimAPI_MakeCylinder.hxx>
#include <BRep_Builder.hxx>
#include <TopoDS_Compound.hxx>
#include <TopoDS_Shape.hxx>
#include <gp_Ax2.hxx>

#include "elementmap/ElementMapPartition.h"
#include "nlohmann/json.hpp"
#include "ops/OpTypes.h"
#include "ops/PatternOp.h"
#include "session/BodyStore.h"
#include "util/Cancel.h"

using nlohmann::json;
namespace ops = onecad::ops;
namespace em = onecad::elementmap;
using onecad::session::BodyStore;

namespace {
int g_failures = 0;

void check(bool condition, const std::string& message) {
    if (!condition) {
        std::fprintf(stderr, "FAIL: %s\n", message.c_str());
        ++g_failures;
    }
}

// A 72×72×4 plate drilled with a 12×12 grid of r=1.5 holes at 6 mm pitch: a
// fuse of two copies offset by half a pitch intersects every hole wall, which
// makes the single pattern fuse long enough to trip a cancel inside it.
TopoDS_Shape perforated_plate() {
    TopoDS_Compound holes;
    BRep_Builder builder;
    builder.MakeCompound(holes);
    for (int i = 0; i < 12; ++i) {
        for (int j = 0; j < 12; ++j) {
            const gp_Ax2 axis(gp_Pnt(3.0 + 6.0 * i, 3.0 + 6.0 * j, -1.0), gp::DZ());
            builder.Add(holes, BRepPrimAPI_MakeCylinder(axis, 1.5, 6.0).Shape());
        }
    }
    BRepAlgoAPI_Cut cut(BRepPrimAPI_MakeBox(72.0, 72.0, 4.0).Shape(), holes);
    return cut.Shape();
}

struct Run {
    ops::OpOutcome outcome;
    double millis = 0.0;
    bool created = false;
    bool source_intact = false;
};

// Legacy fused LinearPattern, count 2, offset by half a pitch along X and Y.
// `trip_after_ms` < 0 runs uncancelled.
Run run_pattern(const TopoDS_Shape& plate, double trip_after_ms) {
    BodyStore bodies;
    bodies.create("body_src", "op0", plate);
    em::ElementMapPartition partition;
    std::vector<std::pair<std::string, json>> sketches;
    std::string last_sketch;
    onecad::CancelToken cancel;
    ops::OpContext ctx{bodies, &sketches, partition, &last_sketch, false, json::object(), &cancel};
    const json op = {{"opType", "LinearPattern"}, {"opId", "oplp"},
                     {"params", {{"sourceBodyId", "body_src"}, {"direction", {1, 1, 0}},
                                 {"spacing", 3.0 * std::sqrt(2.0)}, {"count", 2},
                                 {"fuseResult", true}}}};
    std::thread trip;
    if (trip_after_ms >= 0.0) {
        trip = std::thread([&cancel, trip_after_ms] {
            std::this_thread::sleep_for(std::chrono::duration<double, std::milli>(trip_after_ms));
            cancel.cancel();
        });
    }
    const auto start = std::chrono::steady_clock::now();
    Run run{ops::execute_linear_pattern(ctx, op, "oplp")};
    run.millis = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - start)
                     .count();
    if (trip.joinable()) trip.join();
    run.created = bodies.contains("body_oplp");
    const auto* src = bodies.get("body_src");
    run.source_intact = src && src->geom.IsSame(plate);
    return run;
}

void test_legacy_pattern_fuse_honours_mid_fuse_cancel() {
    const TopoDS_Shape plate = perforated_plate();
    const Run baseline = run_pattern(plate, -1.0);
    check(baseline.outcome.status == ops::OpOutcome::Status::Ok, "uncancelled pattern: Ok");
    check(baseline.created, "uncancelled pattern: body_oplp created");
    std::fprintf(stderr, "uncancelled legacy pattern fuse: %.1f ms\n", baseline.millis);
    // The trip must land inside the fuse, not before it: entry + transform are
    // sub-millisecond, the fuse is the run.
    check(baseline.millis >= 100.0, "fixture fuse is long enough to trip inside (>= 100 ms)");

    const Run cancelled = run_pattern(plate, std::max(5.0, baseline.millis / 10.0));
    std::fprintf(stderr, "cancelled legacy pattern: %.1f ms\n", cancelled.millis);
    check(cancelled.outcome.status == ops::OpOutcome::Status::Cancelled,
          "mid-fuse cancel: CANCELLED, not a published pattern");
    check(cancelled.outcome.body_events.empty(), "mid-fuse cancel: no body event");
    check(!cancelled.created, "mid-fuse cancel: no body_oplp");
    check(cancelled.source_intact, "mid-fuse cancel: source body intact");
}

}  // namespace

int main() {
    test_legacy_pattern_fuse_honours_mid_fuse_cancel();
    if (g_failures == 0) std::fprintf(stderr, "aux_fuse_cancel: all checks passed\n");
    return g_failures;
}
