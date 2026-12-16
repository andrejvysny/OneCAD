// ONECAD-538: a FeaturePattern layout that carries an instance's geometry out
// of the representable range must be refused by name, never reach OCCT. A
// Linear spacing of 1.5e308 used to SIGSEGV inside GC_MakeSegment while the
// face builder chorded the translated sketch profile; this sweep drives Linear
// spacing and Circular axis offset up to the largest finite double.
#include <cmath>
#include <cstdio>
#include <limits>
#include <string>
#include <vector>

#include <BRepPrimAPI_MakeBox.hxx>
#include <TopExp_Explorer.hxx>
#include <TopoDS_Shape.hxx>

#include "elementmap/ElementMapPartition.h"
#include "nlohmann/json.hpp"
#include "session/PlanExecutor.h"
#include "session/ScratchJob.h"
#include "session/Signatures.h"
#include "util/Cancel.h"

using nlohmann::json;
namespace em = onecad::elementmap;
namespace session = onecad::session;

namespace {
int failures = 0;
void check(bool value, const std::string& message) {
    if (!value) { std::fprintf(stderr, "FAIL: %s\n", message.c_str()); ++failures; }
}

constexpr const char* kReason = "FEATURE_PATTERN_EXTENT_OUT_OF_RANGE";
// SCHEMA §7.3 FeaturePattern bound on any instance's displacement, mm.
constexpr double kLimit = 1.0e9;

json rectangle_sketch() {
    return {{"opType", "Sketch"}, {"opId", "record_sketch"},
        {"sourceRecordId", "record_sketch"},
        {"params", {{"sketchId", "source_sketch"}, {"plane", {{"kind", "XY"}}},
            {"entities", json::array({
                {{"id", "a"}, {"type", "Line"}, {"p0", {0, 0}}, {"p1", {10, 0}}},
                {{"id", "b"}, {"type", "Line"}, {"p0", {10, 0}}, {"p1", {10, 8}}},
                {{"id", "c"}, {"type", "Line"}, {"p0", {10, 8}}, {"p1", {0, 8}}},
                {{"id", "d"}, {"type", "Line"}, {"p0", {0, 8}}, {"p1", {0, 0}}}})},
            {"constraints", json::array()}}}};
}

json blind_extrude() {
    return {{"opType", "Extrude"}, {"opId", "record_extrude"},
        {"sourceRecordId", "record_extrude"},
        {"params", {{"sketchId", "source_sketch"}, {"distance", 6.0},
                    {"extrudeMode", "Blind"}, {"booleanMode", "NewBody"}}}};
}

// Hole on the top face of a 40x40x10 box, as the main FeaturePattern suite
// builds it: body + face reference with a live descriptor.
json hole_source(const TopoDS_Shape& box) {
    TopoDS_Shape top;
    for (TopExp_Explorer it(box, TopAbs_FACE); it.More() && top.IsNull(); it.Next())
        if (em::ElementMapPartition::describe(it.Current(), box).center.Z() > 9.5)
            top = it.Current();
    const json face = {{"primary", {{"bodyId", "body_1"}, {"elementId", "face_top"},
                                    {"kind", "face"}}},
        {"intent", {{"kind", "face"}, {"descriptor",
            em::ElementMapPartition::descriptor_to_json(
                em::ElementMapPartition::describe(top, box))}}},
        {"anchor", {{"worldPoint", {10.0, 20.0, 10.0}}}}};
    return {{"opType", "Hole"}, {"opId", "record_hole"}, {"sourceRecordId", "record_hole"},
        {"inputs", json::array({{{"primary", {{"bodyId", "body_1"},
            {"elementId", "body_1"}, {"kind", "body"}}}}, face})},
        {"params", {{"targetBodyId", "body_1"}, {"point", {10.0, 20.0, 10.0}},
                    {"holeType", "simple"}, {"diameter", 4.0}, {"depth", nullptr},
                    {"resultPolicyVersion", 2}}}};
}

session::CandidateResult execute(session::ScratchJob& job, const json& op,
                                 std::string& last) {
    onecad::CancelToken cancel;
    return session::execute_candidate_op(job, op, op.value("opId", "pattern"), last, cancel);
}

json pattern(const json& layout, const json& sources) {
    json ids = json::array();
    for (const json& source : sources) ids.push_back(source["sourceRecordId"]);
    return {{"opType", "FeaturePattern"}, {"opId", "extent_pattern"},
        {"inputs", json::array()},
        {"params", {{"semanticsVersion", 1}, {"count", 3}, {"sourceRecordIds", ids},
                    {"layout", layout}, {"sourceOps", sources}}}};
}

// An out-of-range refusal must be the named one; every refusal must leave the
// predecessor state untouched.
void expect_outcome(session::ScratchJob& job, const json& op, bool must_refuse,
                    const std::string& label) {
    std::string last;
    const std::string before = session::geometry_signature(job.bodies);
    const std::size_t bodies = job.bodies.ids().size();
    std::fprintf(stderr, "case: %s\n", label.c_str());
    const auto result = execute(job, op, last);
    if (result.status == session::CandidateResult::Status::Ok) {
        check(!must_refuse, label + ": out-of-range layout was accepted");
        return;
    }
    const bool named = result.error_code == "OP_FAILED" && !result.diagnostics.empty() &&
        result.diagnostics.front().value("reasonCode", std::string()) == kReason;
    check(named == must_refuse,
          label + (must_refuse ? ": refusal is not " : ": over-refused as ") + kReason +
              " (" + result.error_code + " " + result.error_message + ")");
    check(session::geometry_signature(job.bodies) == before &&
              job.bodies.ids().size() == bodies,
          label + ": refusal left the predecessor geometry intact");
}

std::string tag(double value) {
    char buffer[32];
    std::snprintf(buffer, sizeof buffer, "%.17g", value);
    return buffer;
}

std::vector<double> magnitudes() {
    return {1e3, 1e5, 1e6, 1e7, 1e9, 1e12, 1e15, 1e100, 1e200, 1e300,
            1.5e308, std::numeric_limits<double>::max() / 2,
            std::numeric_limits<double>::max()};
}

bool seed_solid(session::ScratchJob& job) {
    std::string last;
    const bool ok =
        execute(job, rectangle_sketch(), last).status == session::CandidateResult::Status::Ok &&
        execute(job, blind_extrude(), last).status == session::CandidateResult::Status::Ok;
    check(ok, "solid seed builds");
    return ok;
}

// Each layout runs on its own freshly seeded job, so no case inherits a body
// published by the previous one.
void test_solid_chain_sweep() {
    const json sources = json::array({rectangle_sketch(), blind_extrude()});
    for (const double m : magnitudes()) {
        for (const double sign : {1.0, -1.0}) {
            const std::string at = tag(sign * m);
            session::ScratchJob linear_job;
            if (!seed_solid(linear_job)) return;
            const json linear = {{"kind", "Linear"}, {"direction", {1, 0, 0}},
                                 {"spacing", sign * m}};
            // count 3: instance 2 is displaced by 2·spacing.
            expect_outcome(linear_job, pattern(linear, sources), 2 * m > kLimit,
                           "solid Linear spacing " + at);
            session::ScratchJob circular_job;
            if (!seed_solid(circular_job)) return;
            const json circular = {{"kind", "Circular"}, {"axisOrigin", {sign * m, 0, 0}},
                                   {"axisDirection", {0, 0, 1}}, {"angleDeg", 360.0}};
            // 120° about a far axis displaces the world origin by √3·offset.
            expect_outcome(circular_job, pattern(circular, sources),
                           std::sqrt(3.0) * m > kLimit, "solid Circular axis offset " + at);
        }
    }
}

// The pattern replays the source Hole from its journaled input evidence, so
// each job first executes the seed Hole, as the main FeaturePattern suite does.
bool seed_hole(session::ScratchJob& job, const TopoDS_Shape& box, const json& hole) {
    std::string last;
    job.bodies.create("body_1", "box", box);
    const bool ok = execute(job, hole, last).status == session::CandidateResult::Status::Ok;
    check(ok, "seed hole succeeds");
    return ok;
}

void test_hole_chain_sweep() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(40, 40, 10).Shape();
    const json hole = hole_source(box);
    for (const double m : magnitudes()) {
        const std::string at = tag(m);
        session::ScratchJob linear_job;
        if (!seed_hole(linear_job, box, hole)) return;
        const json linear = {{"kind", "Linear"}, {"direction", {0, 1, 0}}, {"spacing", m}};
        expect_outcome(linear_job, pattern(linear, json::array({hole})),
                       2 * m > kLimit, "hole Linear spacing " + at);
        session::ScratchJob job;
        if (!seed_hole(job, box, hole)) return;
        const json circular = {{"kind", "Circular"}, {"axisOrigin", {m, m, 0}},
                               {"axisDirection", {0, 0, 1}}, {"angleDeg", 360.0}};
        expect_outcome(job, pattern(circular, json::array({hole})),
                       std::sqrt(6.0) * m > kLimit, "hole Circular axis offset " + at);
    }
    // Control: a hole pattern that stays on the face still publishes.
    session::ScratchJob job; std::string last;
    if (!seed_hole(job, box, hole)) return;
    const json linear = {{"kind", "Linear"}, {"direction", {1, 0, 0}}, {"spacing", 10.0}};
    const auto result = execute(job, pattern(linear, json::array({hole})), last);
    check(result.status == session::CandidateResult::Status::Ok,
          "ordinary hole Linear pattern still publishes (" + result.error_code + " " +
              result.error_message + ")");
}

// The bound itself: an instance displaced exactly `kLimit` is not refused by
// name, one ulp beyond it is.
void test_limit_boundary() {
    for (const bool beyond : {false, true}) {
        session::ScratchJob job; std::string last;
        const json sketch = rectangle_sketch();
        const json extrude = blind_extrude();
        execute(job, sketch, last);
        execute(job, extrude, last);
        const double spacing = beyond ? std::nextafter(kLimit / 2, 2 * kLimit) : kLimit / 2;
        const json linear = {{"kind", "Linear"}, {"direction", {1, 0, 0}},
                             {"spacing", spacing}};
        std::string label = beyond ? "one ulp beyond the limit" : "exactly at the limit";
        std::fprintf(stderr, "case: %s\n", label.c_str());
        const auto result = execute(job, pattern(linear, json::array({sketch, extrude})), last);
        const bool named = !result.diagnostics.empty() &&
            result.diagnostics.front().value("reasonCode", std::string()) == kReason;
        check(named == beyond, label + ": named refusal iff beyond the limit");
    }
}

// The face builder's own defence: a sketch placed directly at an extreme
// origin (no pattern) must fail or succeed, never crash in GC_MakeSegment.
void test_direct_far_sketch_survives() {
    for (const double m : magnitudes()) {
        session::ScratchJob job; std::string last;
        json sketch = rectangle_sketch();
        sketch["params"]["plane"] = {{"kind", "custom"}, {"origin", {m, 0, 0}}};
        std::fprintf(stderr, "case: direct sketch at %g\n", m);
        const auto placed = execute(job, sketch, last);
        if (placed.status != session::CandidateResult::Status::Ok) continue;
        const std::string before = session::geometry_signature(job.bodies);
        const auto built = execute(job, blind_extrude(), last);
        check(built.status == session::CandidateResult::Status::Ok ||
                  session::geometry_signature(job.bodies) == before,
              "direct far sketch extrude fails cleanly or succeeds");
    }
}

// The guard must not refuse an ordinary pattern: same result as before.
void test_ordinary_spacing_still_patterns() {
    session::ScratchJob job; std::string last;
    const json sketch = rectangle_sketch();
    const json extrude = blind_extrude();
    execute(job, sketch, last);
    execute(job, extrude, last);
    const json linear = {{"kind", "Linear"}, {"direction", {1, 0, 0}}, {"spacing", 17.0}};
    const auto result = execute(job, pattern(linear, json::array({sketch, extrude})), last);
    check(result.status == session::CandidateResult::Status::Ok &&
              job.bodies.get("body_extent_pattern:1") != nullptr,
          "ordinary Linear spacing still publishes every instance");
}
}  // namespace

int main() {
    test_ordinary_spacing_still_patterns();
    test_limit_boundary();
    test_solid_chain_sweep();
    test_hole_chain_sweep();
    test_direct_far_sketch_survives();
    return failures == 0 ? 0 : 1;
}
