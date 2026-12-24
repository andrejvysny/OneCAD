// test_shape_memo.cpp — one plan measures each exact shape once, and never answers
// for a shape that changed (kernel/validation/ShapeMemo.h, session/BodyMetrics.h).
//
// The counts are the point: before the memo every published result was BRepChecked
// four times and every body re-measured after every step. The other half is that a
// remembered answer must equal a fresh one, so the plans below also run in verify
// mode, and each streamed geometry signature is compared with an unremembered one.
//
// No test framework: exit code == failure count.
#include <cstdio>
#include <string>
#include <vector>

#include <BRepAlgoAPI_Fuse.hxx>
#include <BRepPrimAPI_MakeBox.hxx>
#include <BRepPrimAPI_MakeCylinder.hxx>
#include <BRep_Builder.hxx>
#include <BRep_Tool.hxx>
#include <Geom_Surface.hxx>
#include <TopExp.hxx>
#include <TopExp_Explorer.hxx>
#include <TopTools_IndexedMapOfShape.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Compound.hxx>
#include <gp_Ax2.hxx>
#include <gp_Pnt2d.hxx>
#include <gp_Trsf.hxx>
#include <gp_Vec.hxx>

#include "fillet_test_utils.h"
#include "kernel/fillet/FilletBuilder.h"
#include "kernel/validation/ShapeAudit.h"
#include "kernel/validation/ShapeMemo.h"
#include "nlohmann/json.hpp"
#include "ops/OpCommon.h"
#include "protocol/Dispatcher.h"
#include "protocol/Envelope.h"
#include "session/BodyMetrics.h"
#include "session/PlanExecutor.h"
#include "session/ScratchJob.h"
#include "session/ShapeMetrics.h"
#include "session/Signatures.h"
#include "util/Cancel.h"

using nlohmann::json;
using onecad::CancelToken;
using onecad::protocol::Envelope;
using onecad::protocol::HandlerContext;
namespace ops = onecad::ops;
namespace session = onecad::session;
namespace validation = onecad::kernel::validation;
using validation::PublicationTier;
using validation::ShapeMemo;
using validation::ShapeMemoScope;

namespace {

int g_failures = 0;

#define CHECK(cond, ...)                                                          \
    do {                                                                          \
        if (!(cond)) {                                                            \
            std::fprintf(stderr, "FAIL %s:%d: %s | ", __FILE__, __LINE__, #cond); \
            std::fprintf(stderr, __VA_ARGS__);                                    \
            std::fprintf(stderr, "\n");                                           \
            ++g_failures;                                                         \
        }                                                                         \
    } while (0)

// ── plans ───────────────────────────────────────────────────────────────────

json line(const std::string& id, double x0, double y0, double x1, double y1) {
    return {{"id", id}, {"type", "Line"}, {"p0", {x0, y0}}, {"p1", {x1, y1}}};
}

json sketch_op(std::uint64_t step, const std::string& sketch_id, json entities) {
    return {{"opType", "Sketch"},
            {"opId", "op" + std::to_string(step)},
            {"stepIndex", step},
            {"params",
             {{"sketchId", sketch_id},
              {"plane", {{"kind", "XY"}}},
              {"entities", std::move(entities)},
              {"constraints", json::array()}}}};
}

json rect(double x0, double y0, double w, double h) {
    return json::array({line("e1", x0, y0, x0 + w, y0), line("e2", x0 + w, y0, x0 + w, y0 + h),
                        line("e3", x0 + w, y0 + h, x0, y0 + h), line("e4", x0, y0 + h, x0, y0)});
}

json circle(double x, double y, double r) {
    return json::array({{{"id", "c1"}, {"type", "Circle"}, {"center", {x, y}}, {"radius", r}}});
}

json new_body_op(std::uint64_t step, const std::string& sketch_id, double distance) {
    return {{"opType", "Extrude"},
            {"opId", "op" + std::to_string(step)},
            {"stepIndex", step},
            {"params",
             {{"sketchId", sketch_id},
              {"distance", distance},
              {"extrudeMode", "Blind"},
              {"booleanMode", "NewBody"}}}};
}

json cut_op(std::uint64_t step, const std::string& sketch_id, const std::string& target) {
    json primary = {{"bodyId", target}, {"elementId", target}, {"kind", "body"}};
    return {{"opType", "Extrude"},
            {"opId", "op" + std::to_string(step)},
            {"stepIndex", step},
            {"inputs", json::array({{{"primary", primary}}})},
            {"params",
             {{"sketchId", sketch_id},
              {"distance", 1.0},
              {"extrudeMode", "ThroughAll"},
              {"booleanMode", "Cut"},
              {"targetBodyId", target}}}};
}

// A plate, then `cuts` round holes one step at a time: `1 + cuts` published results.
json plate_with_holes(int cuts) {
    json plan = json::array({sketch_op(0, "sk0", rect(0, 0, 60, 20)), new_body_op(1, "sk0", 5)});
    for (int i = 0; i < cuts; ++i) {
        const std::string sketch_id = "hole" + std::to_string(i);
        plan.push_back(sketch_op(plan.size(), sketch_id, circle(6.0 + 10.0 * i, 10, 3)));
        plan.push_back(cut_op(plan.size(), sketch_id, "body_op1"));
    }
    return plan;
}

json disjoint_bodies(int count) {
    json plan = json::array();
    for (int i = 0; i < count; ++i) {
        const std::string sketch_id = "sk" + std::to_string(i);
        plan.push_back(sketch_op(plan.size(), sketch_id, rect(30.0 * i, 0, 10, 10)));
        plan.push_back(new_body_op(plan.size(), sketch_id, 5.0 + i));
    }
    return plan;
}

// The §12 geometry signature with nothing remembered: new records, a new memo.
std::string unremembered_signature(const session::BodyStore& bodies) {
    ShapeMemo empty;
    const ShapeMemoScope scope(empty);
    session::BodyStore fresh;
    for (const auto& [id, body] : bodies.all()) fresh.create(id, body.provenance, body.geom);
    return session::geometry_signature(fresh);
}

// Runs `plan` into `job`, holding every streamed signature to a fresh measurement.
void run(session::ScratchJob& job, const json& plan) {
    CancelToken token;
    std::size_t steps = 0;
    HandlerContext ctx{token, [](int) {}, [&](Envelope& event) {
                           ++steps;
                           const std::string sent =
                               event.result["signatures"]["geometry"].get<std::string>();
                           CHECK(sent == unremembered_signature(job.bodies),
                                 "step %zu streamed a stale geometry signature", steps);
                       }};
    session::execute_plan_ops(job, plan, 1, 1, ctx, ops::ValidationMode::CommitAuthoritative);
    CHECK(job.stopped_reason == "completed", "plan stopped: %s / %s", job.stopped_reason.c_str(),
          session::per_step_json(job).dump().c_str());
    CHECK(steps == plan.size(), "%zu of %zu steps streamed", steps, plan.size());
}

void test_a_plan_checks_each_result_once() {
    constexpr int kCuts = 4;
    session::ScratchJob job;
    run(job, plate_with_holes(kCuts));
    const validation::ShapeWork& work = job.shape_memo.work();
    std::fprintf(stderr,
                 "plate: brep=%zu base=%zu tierB=%zu volume=%zu bounded=%zu metrics=%zu reused=%zu "
                 "outdated=%zu\n",
                 work.brep_checks, work.base_evidence, work.tier_b_evidence, work.volumes,
                 work.bounded_volumes, work.body_metrics, work.reused, work.outdated);
    constexpr std::size_t kResults = 1 + kCuts;  // every other step is a Sketch
    CHECK(work.brep_checks == kResults, "BRepCheck ran %zu times for %zu results",
          work.brep_checks, kResults);
    CHECK(work.base_evidence == kResults, "%zu base audits", work.base_evidence);
    CHECK(work.tier_b_evidence == kResults, "%zu Tier B audits", work.tier_b_evidence);
    // A cut publishes the compound OCCT returned and ranks the solid inside it.
    CHECK(work.volumes == kResults + kCuts, "%zu volume integrations", work.volumes);
    CHECK(work.bounded_volumes == kResults, "%zu error-bounded integrations",
          work.bounded_volumes);
    CHECK(job.shape_memo.size() <= ShapeMemo::kCapacity, "%zu entries", job.shape_memo.size());
}

void test_a_body_is_measured_when_it_changes() {
    // More bodies than the memo holds shapes: the metrics must not depend on it.
    constexpr std::size_t kBodies = ShapeMemo::kCapacity + 4;
    session::ScratchJob job;
    run(job, disjoint_bodies(static_cast<int>(kBodies)));
    CHECK(job.bodies.size() == kBodies, "%zu bodies", job.bodies.size());
    CHECK(job.shape_memo.work().body_metrics == kBodies,
          "%zu metric runs for %zu bodies over %zu steps", job.shape_memo.work().body_metrics,
          kBodies, 2 * kBodies);
    CHECK(job.shape_memo.size() == ShapeMemo::kCapacity, "memo holds %zu shapes",
          job.shape_memo.size());
}

void test_verify_mode_finds_no_difference() {
    session::ScratchJob job;
    job.shape_memo.set_verify(true);
    run(job, plate_with_holes(3));
    CHECK(job.shape_memo.work().reused > 0, "the plan reused nothing");
    CHECK(job.shape_memo.work().mismatches == 0, "%zu remembered facts differ from fresh ones",
          job.shape_memo.work().mismatches);
}

// ── the memo itself ─────────────────────────────────────────────────────────

TopoDS_Vertex first_vertex(const TopoDS_Shape& shape) {
    TopTools_IndexedMapOfShape vertices;
    TopExp::MapShapes(shape, TopAbs_VERTEX, vertices);
    return TopoDS::Vertex(vertices(1));
}

void test_tiers_stay_separate() {
    ShapeMemo memo;
    const ShapeMemoScope scope(memo);
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(10, 20, 30).Shape();
    const auto tier_a = validation::collect_shape_evidence(box, PublicationTier::TierA);
    CHECK(!tier_a.self_interference_checked && !tier_a.manifold_checked, "Tier A ran Tier B work");
    const auto tier_b = validation::collect_shape_evidence(box, PublicationTier::TierB);
    CHECK(tier_b.self_interference_checked && tier_b.manifold_checked, "Tier B was cut short");
    const auto again = validation::collect_shape_evidence(box, PublicationTier::TierA);
    CHECK(again.to_json() == tier_a.to_json(), "Tier A answered with Tier B evidence");
    const validation::ShapeWork& work = memo.work();
    CHECK(work.base_evidence == 1 && work.tier_b_evidence == 1, "%zu base, %zu Tier B",
          work.base_evidence, work.tier_b_evidence);
}

void test_cancelled_evidence_is_not_kept() {
    ShapeMemo memo;
    const ShapeMemoScope scope(memo);
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(10, 20, 30).Shape();
    CancelToken cancelled;
    cancelled.cancel();
    const auto cut_short =
        validation::collect_shape_evidence(box, PublicationTier::TierB, &cancelled);
    CHECK(!cut_short.error.empty() && !cut_short.self_interference_checked,
          "a cancelled audit must say so");
    const auto complete = validation::collect_shape_evidence(box, PublicationTier::TierB);
    CHECK(complete.error.empty() && complete.self_interference_checked,
          "the cancelled audit was remembered: %s", complete.error.c_str());
    CHECK(memo.work().tier_b_evidence == 1, "%zu Tier B runs", memo.work().tier_b_evidence);
    const auto stopped =
        validation::collect_shape_evidence(box, PublicationTier::TierB, &cancelled);
    CHECK(!stopped.error.empty(), "a cancelled job passed the gate on remembered evidence");
}

// Cancelled while the pass runs, not before it.
void test_evidence_cut_short_inside_is_not_kept() {
    ShapeMemo memo;
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1, 1, 1).Shape();
    const auto complete = [](const validation::ShapeEvidence& e) { return e.error.empty(); };
    validation::ShapeEvidence cut_short;
    cut_short.error = "self-interference check cancelled";
    memo.answer(box, validation::kTierBEvidence, [&] { return cut_short; }, complete);
    const auto next = memo.answer(
        box, validation::kTierBEvidence, [] { return validation::ShapeEvidence{}; }, complete);
    CHECK(next.error.empty(), "evidence cut short by a cancel was remembered");
}

void test_failed_measurements_are_not_kept() {
    ShapeMemo memo;
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1, 1, 1).Shape();
    const auto keep = [](const validation::VolumeMeasurement& v) { return v.measured; };
    const auto failed = memo.answer(
        box, validation::kBoundedVolume, [] { return validation::VolumeMeasurement{}; }, keep);
    CHECK(!failed.measured, "the failure must reach the caller");
    const auto retried = memo.answer(
        box, validation::kBoundedVolume,
        [] { return validation::VolumeMeasurement{1.0, 0.0, true}; }, keep);
    CHECK(retried.measured, "a failed measurement was remembered");
    bool threw = false;
    try {
        memo.answer(
            box, validation::kBrepValid, []() -> bool { throw 1; }, [](bool) { return true; });
    } catch (int) {
        threw = true;
    }
    CHECK(threw, "a throwing measurement must throw");
    CHECK(memo.answer(
              box, validation::kBrepValid, [] { return true; }, [](bool) { return true; }),
          "a throwing measurement left an answer behind");
}

void test_another_eps_is_another_measurement() {
    ShapeMemo memo;
    const ShapeMemoScope scope(memo);
    const TopoDS_Shape rod = BRepPrimAPI_MakeCylinder(3, 10).Shape();
    ops::measure_volume(rod);
    ops::measure_volume(rod);
    ops::measure_volume(rod, 1.0e-3);
    CHECK(memo.work().bounded_volumes == 1 && memo.work().reused == 1, "%zu runs, %zu reused",
          memo.work().bounded_volumes, memo.work().reused);
}

void test_location_and_orientation_are_part_of_the_key() {
    ShapeMemo memo;
    const ShapeMemoScope scope(memo);
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(10, 10, 10).Shape();
    gp_Trsf shift;
    shift.SetTranslation(gp_Vec(5, 0, 0));
    const TopoDS_Shape moved = box.Moved(TopLoc_Location(shift));
    const double centre_x = session::volume_properties(box).centre.X();
    CHECK(session::volume_properties(moved).centre.X() != centre_x, "a moved body kept its centre");
    CHECK(session::shape_volume(box.Reversed()) < 0.0, "a reversed solid kept its volume");
    CHECK(memo.work().volumes == 3, "%zu integrations", memo.work().volumes);
}

void test_outside_a_scope_nothing_is_remembered() {
    ShapeMemo memo;
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1, 2, 3).Shape();
    {
        const ShapeMemoScope outer(memo);
        ShapeMemo inner_memo;
        {
            const ShapeMemoScope inner(inner_memo);
            validation::brep_valid(box);
        }
        validation::brep_valid(box);
        CHECK(inner_memo.work().brep_checks == 1 && memo.work().brep_checks == 1,
              "a nested scope must restore the outer one");
    }
    CHECK(ShapeMemoScope::active() == nullptr, "a scope outlived its block");
    validation::brep_valid(box);
    CHECK(memo.work().brep_checks == 1 && memo.work().reused == 0, "measured without a scope");
}

// ── shapes changed in place ─────────────────────────────────────────────────

void test_a_raised_tolerance_is_seen() {
    ShapeMemo memo;
    const ShapeMemoScope scope(memo);
    session::BodyStore bodies;
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(10, 10, 10).Shape();
    session::BodyRecord& body = bodies.create("body", "op", box);
    const auto before = validation::collect_shape_evidence(box, PublicationTier::TierB);
    session::body_metrics(body);
    const auto measured_before = body.measured;

    BRep_Builder().UpdateVertex(first_vertex(box), 0.25);

    const auto after = validation::collect_shape_evidence(box, PublicationTier::TierB);
    CHECK(after.tolerances.vertex == 0.25 && before.tolerances.vertex < 0.25,
          "vertex tolerance reported as %g", after.tolerances.vertex);
    CHECK(memo.work().outdated == 1, "%zu entries outdated", memo.work().outdated);
    CHECK(session::body_metrics(body) == session::compute_shape_metrics(box), "body metrics");
    CHECK(body.measured != measured_before, "metrics of a changed shape were reused");
}

// Every kind of in-place write the kernel makes must end the entry; adding the body
// to a compound, which only clears a builder flag, must not.
void test_every_in_place_write_is_seen() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(10, 10, 10).Shape();
    TopTools_IndexedMapOfShape edges, faces;
    TopExp::MapShapes(box, TopAbs_EDGE, edges);
    TopExp::MapShapes(box, TopAbs_FACE, faces);
    const TopoDS_Edge edge = TopoDS::Edge(edges(1));
    const TopoDS_Face face = TopoDS::Face(faces(1));
    const BRep_Builder builder;

    validation::ShapeState state(box);
    const auto changed = [&](const char* what) {
        CHECK(!state.holds_for(box), "%s went unseen", what);
        state = validation::ShapeState(box);
        CHECK(state.holds_for(box), "the state after \"%s\" does not hold", what);
    };

    TopoDS_Compound group;
    builder.MakeCompound(group);
    builder.Add(group, box);
    CHECK(state.holds_for(box), "grouping a body is not a change to it");

    builder.UpdateEdge(edge, 0.01);
    changed("an edge tolerance");
    builder.UpdateFace(face, 0.02);
    changed("a face tolerance");
    builder.SameParameter(edge, false);
    changed("the SameParameter flag");
    builder.Range(edge, 0.0, 9.0);
    changed("an edge range");
    double first = 0.0, last = 0.0;
    const Handle(Geom_Curve) curve = BRep_Tool::Curve(edge, first, last);
    builder.UpdateEdge(edge, Handle(Geom_Curve)::DownCast(curve->Copy()), 0.01);
    changed("a replaced 3D curve");
    builder.NaturalRestriction(face, true);
    changed("NaturalRestriction");
    const TopoDS_Vertex vertex = first_vertex(box);
    builder.UpdateVertex(vertex, gp_Pnt(0, 0, 1.0e-9), BRep_Tool::Tolerance(vertex));
    changed("a vertex point");

    // BRepCheck compares these with the vertices; no other field moves with them.
    gp_Pnt2d start, end;
    BRep_Tool::UVPoints(edge, face, start, end);
    BRep_Tool::SetUVPoints(edge, face, start, gp_Pnt2d(end.X() + 1.0, end.Y()));
    changed("the end of a pcurve");
    builder.UpdateVertex(vertex, 0.5, 0.5, face, 0.01);
    changed("a vertex on a surface");
    builder.UpdateVertex(vertex, 0.5, 0.75, face, 0.01);
    changed("its second surface parameter");

    const TopoDS_Shape tube = BRepPrimAPI_MakeCylinder(5, 10).Shape();
    for (TopExp_Explorer walls(tube, TopAbs_FACE); walls.More(); walls.Next()) {
        const TopoDS_Face wall = TopoDS::Face(walls.Current());
        for (TopExp_Explorer it(wall, TopAbs_EDGE); it.More(); it.Next()) {
            const TopoDS_Edge seam = TopoDS::Edge(it.Current().Oriented(TopAbs_REVERSED));
            if (!BRep_Tool::IsClosed(seam, wall)) continue;
            const validation::ShapeState before(tube);
            BRep_Tool::UVPoints(seam, wall, start, end);
            BRep_Tool::SetUVPoints(seam, wall, start, gp_Pnt2d(end.X(), end.Y() + 1.0));
            CHECK(!before.holds_for(tube), "the end of a seam's second pcurve went unseen");
        }
    }
}

// The kernel's own case: blending a body writes into that body. Whatever it does, an
// audit through the memo has to match one that never saw a memo.
void test_audits_after_a_blend_match_fresh_ones() {
    namespace ft = onecad::tests::fillet;
    struct Blend {
        const char* name;
        TopoDS_Shape body;
        std::vector<TopoDS_Edge> edges;
        double radius;
    };
    std::vector<Blend> blends;
    const TopoDS_Shape cube = ft::box();
    blends.push_back({"every edge of a box", cube, ft::all_edges(cube), 2.0});
    const TopoDS_Shape other_cube = ft::box();
    blends.push_back({"an oversized radius", other_cube,
                      {ft::vertical_edges(other_cube).front()}, 11.0});
    const TopoDS_Shape crossed =
        BRepAlgoAPI_Fuse(BRepPrimAPI_MakeBox(gp_Pnt(-10, -10, -5), 20, 20, 10).Shape(),
                         BRepPrimAPI_MakeCylinder(gp_Ax2(gp_Pnt(0, 0, 0), gp_Dir(0.2, 0, 1)), 3, 15)
                             .Shape())
            .Shape();
    blends.push_back({"a leaning boss", crossed, ft::all_edges(crossed), 0.5});

    for (const Blend& blend : blends) {
        ShapeMemo memo;
        const ShapeMemoScope scope(memo);
        validation::audit_shape(blend.body);
        onecad::kernel::fillet::FilletBuilder(blend.body, ft::resolved(blend.body, blend.edges),
                                              blend.radius)
            .build();
        const json remembered = validation::audit_shape(blend.body).to_json();
        std::fprintf(stderr, "blend of %s: %zu entries outdated in place\n", blend.name,
                     memo.work().outdated);
        ShapeMemo empty;
        const ShapeMemoScope fresh(empty);
        CHECK(remembered == validation::audit_shape(blend.body).to_json(),
              "%s: the audit of the input is stale", blend.name);
    }
}

#ifndef ONECAD_SHAPE_MEMO_VERIFY  // that build aborts on the mismatch provoked here
void test_verify_mode_reports_a_difference() {
    ShapeMemo memo;
    const ShapeMemoScope scope(memo);
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(10, 10, 10).Shape();
    const double before = session::shape_volume(box);
    // Editing a surface OBJECT is the one change ShapeState documents as unseen.
    TopTools_IndexedMapOfShape faces;
    TopExp::MapShapes(box, TopAbs_FACE, faces);
    BRep_Tool::Surface(TopoDS::Face(faces(1)))->Translate(gp_Vec(-5, 0, 0));
    CHECK(session::shape_volume(box) == before, "expected the documented blind spot");
    memo.set_verify(true);
    CHECK(session::shape_volume(box) != before, "verify mode must answer with the fresh value");
    CHECK(memo.work().mismatches == 1, "%zu mismatches", memo.work().mismatches);
}
#endif

void test_metrics_follow_the_record() {
    session::BodyStore bodies;
    const TopoDS_Shape small = BRepPrimAPI_MakeBox(1, 1, 1).Shape();
    const TopoDS_Shape large = BRepPrimAPI_MakeBox(2, 2, 2).Shape();
    bodies.create("body", "op1", small);
    CHECK(session::body_metrics(*bodies.get("body")).volume ==
              session::compute_shape_metrics(small).volume,
          "first measurement");
    const session::BodyStore snapshot = bodies;  // a rollback copy keeps its own answer
    bodies.create("body", "op2", large);
    CHECK(bodies.get("body")->measured == nullptr, "a new geometry kept the old metrics");
    CHECK(session::body_metrics(*bodies.get("body")) == session::compute_shape_metrics(large),
          "metrics of the replacement");
    bodies = snapshot;
    CHECK(session::body_metrics(*bodies.get("body")) == session::compute_shape_metrics(small),
          "metrics after the rollback");
    bodies.get_mut("body")->geom = large;  // assigned around create(): still not trusted
    CHECK(session::body_metrics(*bodies.get("body")) == session::compute_shape_metrics(large),
          "metrics of a directly assigned geometry");
}

}  // namespace

int main() {
    test_a_plan_checks_each_result_once();
    test_a_body_is_measured_when_it_changes();
    test_verify_mode_finds_no_difference();
    test_tiers_stay_separate();
    test_cancelled_evidence_is_not_kept();
    test_evidence_cut_short_inside_is_not_kept();
    test_failed_measurements_are_not_kept();
    test_another_eps_is_another_measurement();
    test_location_and_orientation_are_part_of_the_key();
    test_outside_a_scope_nothing_is_remembered();
    test_a_raised_tolerance_is_seen();
    test_every_in_place_write_is_seen();
    test_audits_after_a_blend_match_fresh_ones();
#ifndef ONECAD_SHAPE_MEMO_VERIFY
    test_verify_mode_reports_a_difference();
#endif
    test_metrics_follow_the_record();
    if (g_failures == 0) std::fprintf(stderr, "test_shape_memo: all checks passed\n");
    return g_failures;
}
