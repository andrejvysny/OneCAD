// test_shell_named_refusals.cpp — ONECAD-243 / ONECAD-244 Shell hardening.
//
// 1. Compound targets. A Boolean result is a COMPOUND wrapping one solid. Shell
//    must hollow it exactly like the bare solid (OffsetFace normalises such input
//    before BRepOffset; MakeThickSolid is measured to need no normalisation, and
//    this pins that): a compound-wrapped box and a fused two-box body whose top is
//    split into coplanar faces both publish the analytic cup.
// 2. Tangent fillet next to the opening (ONECAD-243). On the pinned kernel
//    MakeThickSolidByJoin returns the body unchanged at every thickness when the
//    open face is tangent to a fillet — with or without any hole. The refusal must
//    name that cause and not suggest another thickness; the body stays intact.
// 3. Through hole crossing the fillet-tangent opening (ONECAD-244). No
//    join/intersection configuration builds it here, yet the same hole without the
//    fillet shells exactly. The refusal keeps SHELL_CONSTRUCTION_FAILED and names
//    both facts; the body stays intact.
// Oracles: status, message keywords, analytic volumes. No raw topology counts.
#include <cmath>
#include <cstdio>
#include <string>
#include <utility>
#include <vector>

#include <BRepAlgoAPI_Cut.hxx>
#include <BRepAlgoAPI_Fuse.hxx>
#include <BRepFilletAPI_MakeFillet.hxx>
#include <BRepPrimAPI_MakeBox.hxx>
#include <BRepPrimAPI_MakeCylinder.hxx>
#include <BRep_Builder.hxx>
#include <TopExp.hxx>
#include <TopTools_IndexedMapOfShape.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Compound.hxx>
#include <gp_Ax2.hxx>

#include "elementmap/ElementMapPartition.h"
#include "nlohmann/json.hpp"
#include "ops/OpTypes.h"
#include "ops/ShellOp.h"
#include "session/BodyStore.h"
#include "session/ShapeMetrics.h"
#include "util/Cancel.h"

using nlohmann::json;
namespace ops = onecad::ops;
namespace em = onecad::elementmap;
using onecad::session::BodyStore;

namespace {
int g_failures = 0;
void check(bool cond, const std::string& msg) {
    if (!cond) {
        std::fprintf(stderr, "FAIL: %s\n", msg.c_str());
        ++g_failures;
    }
}
constexpr double kPi = 3.14159265358979323846;

double vol(const TopoDS_Shape& s) { return onecad::session::shape_volume(s); }

TopoDS_Shape face_at(const TopoDS_Shape& shape, const gp_Pnt& p) {
    TopTools_IndexedMapOfShape faces;
    TopExp::MapShapes(shape, TopAbs_FACE, faces);
    TopoDS_Shape best;
    double best_d2 = -1.0;
    for (int i = 1; i <= faces.Extent(); ++i) {
        const double d2 = em::ElementMapPartition::describe(faces(i)).center.SquareDistance(p);
        if (best_d2 < 0.0 || d2 < best_d2) {
            best_d2 = d2;
            best = faces(i);
        }
    }
    return best;
}

struct Result {
    ops::OpOutcome outcome;
    double before = 0.0, after = 0.0;
};

// Shells `body` at thickness `t` with the face whose CENTRE is nearest `at` opened
// (callers pass the intended face's centre: a corner point can pick a side wall).
Result shell(const TopoDS_Shape& body, const gp_Pnt& at, double t) {
    BodyStore bodies;
    bodies.create("body_1", "op0", body);
    em::ElementMapPartition part;
    const TopoDS_Shape face = face_at(body, at);
    const json input = {
        {"primary", {{"bodyId", "body_1"}, {"elementId", "el_open"}, {"kind", "face"}}},
        {"intent",
         {{"kind", "face"},
          {"descriptor", em::ElementMapPartition::descriptor_to_json(
                             em::ElementMapPartition::describe(face))}}},
        {"anchor", {{"worldPoint", {at.X(), at.Y(), at.Z()}}}}};
    const json op = {{"opType", "Shell"},
                     {"opId", "opsh"},
                     {"inputs", json::array({input})},
                     {"params",
                      {{"thickness", t}, {"targetBodyId", "body_1"}, {"openFaces", {"el_open"}}}}};
    std::vector<std::pair<std::string, json>> sketches;
    std::string last;
    onecad::CancelToken cancel;
    ops::OpContext ctx{bodies, &sketches, part, &last, false, json::object(), &cancel};
    Result r;
    r.before = vol(body);
    r.outcome = ops::execute_shell(ctx, op, "opsh");
    r.after = vol(bodies.get("body_1")->geom);
    return r;
}

bool near(double a, double b) { return std::abs(a - b) <= 1e-6 * std::max(1.0, std::abs(b)); }
bool has(const std::string& s, const char* word) { return s.find(word) != std::string::npos; }

// ── 1. compound targets ─────────────────────────────────────────────────────────
void test_compound_targets() {
    // Box 40×20×25 open top, t = 2: 20000 − 36·16·23 = 6752.
    const double want = 40.0 * 20.0 * 25.0 - 36.0 * 16.0 * 23.0;
    const gp_Pnt top(20, 10, 25);

    TopoDS_Compound wrapped;
    BRep_Builder builder;
    builder.MakeCompound(wrapped);
    builder.Add(wrapped, BRepPrimAPI_MakeBox(40.0, 20.0, 25.0).Shape());
    const Result w = shell(wrapped, top, 2.0);
    check(w.outcome.status == ops::OpOutcome::Status::Ok,
          "compound-wrapped box: Ok (" + w.outcome.error_message + ")");
    check(near(w.after, want), "compound-wrapped box: analytic cup " + std::to_string(want) +
                                   " (got " + std::to_string(w.after) + ")");

    // Two touching boxes fused: a BOP compound whose top is two coplanar faces.
    const TopoDS_Shape left = BRepPrimAPI_MakeBox(20.0, 20.0, 25.0).Shape();
    const TopoDS_Shape right = BRepPrimAPI_MakeBox(gp_Pnt(20, 0, 0), 20.0, 20.0, 25.0).Shape();
    const TopoDS_Shape fused = BRepAlgoAPI_Fuse(left, right).Shape();
    check(fused.ShapeType() == TopAbs_COMPOUND, "fused body is a BOP compound");
    const Result f = shell(fused, gp_Pnt(10, 10, 25), 2.0);
    check(f.outcome.status == ops::OpOutcome::Status::Ok,
          "fused compound: Ok (" + f.outcome.error_message + ")");
    check(near(f.after, want), "fused compound: analytic cup " + std::to_string(want) +
                                   " (got " + std::to_string(f.after) + ")");
}

// ── 2 + 3. the ONECAD-243/244 body: 50×20×15, r = 2 on the +Y top edge ─────────
TopoDS_Shape filleted_block() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(50.0, 20.0, 15.0).Shape();
    BRepFilletAPI_MakeFillet fillet(box);
    TopTools_IndexedMapOfShape edges;
    TopExp::MapShapes(box, TopAbs_EDGE, edges);
    for (int i = 1; i <= edges.Extent(); ++i) {
        const gp_Pnt c = em::ElementMapPartition::describe(edges(i)).center;
        if (std::abs(c.Y() - 20.0) < 1e-9 && std::abs(c.Z() - 15.0) < 1e-9) {
            fillet.Add(2.0, TopoDS::Edge(edges(i)));
        }
    }
    return fillet.Shape();
}

// A refusal must leave the predecessor intact; an Ok must actually hollow.
void check_honest(const std::string& tag, const Result& r) {
    std::fprintf(stderr, "%s: %s before %.4f after %.4f %s\n", tag.c_str(),
                 r.outcome.status == ops::OpOutcome::Status::Ok ? "Ok" : "refused", r.before,
                 r.after, r.outcome.error_message.c_str());
    if (r.outcome.status == ops::OpOutcome::Status::Ok) {
        check(r.after < r.before - 1000.0, tag + ": Ok must remove material");
        return;
    }
    check(r.outcome.status == ops::OpOutcome::Status::Failed, tag + ": recoverable failure");
    check(near(r.after, r.before), tag + ": predecessor intact");
}

void test_tangent_fillet_opening() {
    const TopoDS_Shape body = filleted_block();
    check(near(vol(body), 15000.0 - (1.0 - kPi / 4.0) * 4.0 * 50.0), "243 anchor 14957.0796");
    for (const double t : {1.0, 1.5, 2.0, 3.0}) {
        const std::string tag = "tangent fillet t=" + std::to_string(t);
        const Result r = shell(body, gp_Pnt(25, 9, 15), t);
        check_honest(tag, r);
        if (r.outcome.status == ops::OpOutcome::Status::Ok) continue;  // another kernel
        const std::string& m = r.outcome.error_message;
        check(has(m, "tangent") && has(m, "fillet"), tag + ": names the cause (" + m + ")");
        check(!has(m, "different thickness") && !has(m, "smaller thickness"),
              tag + ": no thickness advice (" + m + ")");
        check(has(m, "not support"), tag + ": planar opening beside a fillet (" + m + ")");
    }
}

// Opening the fillet face itself is thickness-dependent on the pinned kernel (it shells
// at t <= 0.5 and no-ops from t = 0.75), so its tangent fact keeps the thickness
// advice and never claims the opening is unsupported.
void test_fillet_face_opening() {
    const TopoDS_Shape body = filleted_block();
    const gp_Pnt on_fillet(25, 18.0 + std::sqrt(2.0), 13.0 + std::sqrt(2.0));
    for (const double t : {0.25, 0.5, 1.0, 2.0}) {
        const std::string tag = "fillet face t=" + std::to_string(t);
        const Result r = shell(body, on_fillet, t);
        check_honest(tag, r);
        if (t <= 0.5) {
            // The premise of keeping the advice: this opening shells when thin.
            check(r.outcome.status == ops::OpOutcome::Status::Ok,
                  tag + ": Ok (" + r.outcome.error_message + ")");
            continue;
        }
        if (r.outcome.status == ops::OpOutcome::Status::Ok) continue;  // another kernel
        const std::string& m = r.outcome.error_message;
        check(has(m, "tangent") && !has(m, "not support"),
              tag + ": tangent fact, no unsupported claim (" + m + ")");
        check(has(m, "smaller thickness"), tag + ": thickness advice (" + m + ")");
    }
}

void test_through_hole_opening() {
    const TopoDS_Shape drill =
        BRepPrimAPI_MakeCylinder(gp_Ax2(gp_Pnt(25, 10, -1), gp_Dir(0, 0, 1)), 3.3, 17.0).Shape();
    const TopoDS_Shape body = BRepAlgoAPI_Cut(filleted_block(), drill).Shape();
    for (const double t : {1.5, 2.0}) {
        const std::string tag = "through hole t=" + std::to_string(t);
        const Result r = shell(body, gp_Pnt(25, 9, 15), t);
        check_honest(tag, r);
        if (r.outcome.status == ops::OpOutcome::Status::Ok) continue;  // another kernel
        const std::string& m = r.outcome.error_message;
        check(has(m, "hole") && has(m, "tangent") && has(m, "not support"),
              tag + ": names the hole and the fillet (" + m + ")");
        if (r.outcome.error_code != "OP_FAILED") continue;  // GEOMETRY_INVALID publication
        const auto& d = r.outcome.diagnostics;
        check(!d.empty() && d[0].value("code", "") == "SHELL_CONSTRUCTION_FAILED",
              tag + ": keeps SHELL_CONSTRUCTION_FAILED");
        // The exact text crates/onecad-ui/src/reason_text_tests.rs presents: the host drops
        // the prefix and its toast cuts at 180 characters, which would lose the advice.
        check(!d.empty() && d[0].value("message", "") ==
                                "Shell operation failed: the selected opening is crossed by a hole and "
                                "is tangent-continuous to a kept face (for example a fillet); Shell does "
                                "not support this opening. Choose a different opening.",
              tag + ": diagnostic text the host presents (" + m + ")");
    }
}

// The hole alone is not the ONECAD-244 cause on the pinned kernel: without the fillet
// the same Ø6.6 block shells exactly (cavity minus the tube of outer radius rh + t
// the hole wall keeps). A through-holed body that DOES fail (Ø12 box, measured
// GEOMETRY_INVALID here) names the hole and never invents a fillet.
void test_hole_without_fillet() {
    const TopoDS_Shape drill =
        BRepPrimAPI_MakeCylinder(gp_Ax2(gp_Pnt(25, 10, -1), gp_Dir(0, 0, 1)), 3.3, 17.0).Shape();
    const TopoDS_Shape body = BRepAlgoAPI_Cut(BRepPrimAPI_MakeBox(50.0, 20.0, 15.0).Shape(), drill).Shape();
    for (const double t : {1.0, 2.0}) {
        const std::string tag = "hole without fillet t=" + std::to_string(t);
        const Result r = shell(body, gp_Pnt(25, 10, 15), t);
        check_honest(tag, r);
        const std::string& m = r.outcome.error_message;
        if (r.outcome.status != ops::OpOutcome::Status::Ok) {
            check(has(m, "hole") && !has(m, "tangent") && !has(m, "not support") &&
                      has(m, "thickness"),
                  tag + ": facts only, thickness advice kept (" + m + ")");
            continue;
        }
        const double cavity = (50 - 2 * t) * (20 - 2 * t) * (15 - t);
        const double kept_tube = kPi * (3.3 + t) * (3.3 + t) * (15 - t);
        const double want = r.before - (cavity - kept_tube);
        check(near(r.after, want), tag + ": analytic " + std::to_string(want) + " (got " +
                                       std::to_string(r.after) + ")");
    }

    const TopoDS_Shape bore =
        BRepPrimAPI_MakeCylinder(gp_Ax2(gp_Pnt(20, 10, -1), gp_Dir(0, 0, 1)), 6.0, 27.0).Shape();
    const TopoDS_Shape bored = BRepAlgoAPI_Cut(BRepPrimAPI_MakeBox(40.0, 20.0, 25.0).Shape(), bore).Shape();
    const Result r = shell(bored, gp_Pnt(20, 10, 25), 2.0);
    check_honest("Ø12 bore", r);
    if (r.outcome.status != ops::OpOutcome::Status::Ok) {
        const std::string& m = r.outcome.error_message;
        check(has(m, "hole") && !has(m, "tangent") && !has(m, "not support") &&
                  has(m, "thickness"),
              "Ø12 bore: names the hole only, keeps thickness advice (" +
                  r.outcome.error_code + ": " + m + ")");
    }
}

// A hole alone is thickness-dependent, so its refusal must never claim the opening
// is unsupported. Measured here: the fillet-free Ø6.6 block shells at t = 1..3 and
// its construction fails from t = 3.5, once the kept wall tube (outer radius
// 3.3 + t) reaches the 10 mm half-width walls. The refusal states the hole fact
// and keeps the thickness advice that would actually recover it.
void test_hole_refusal_keeps_thickness_advice() {
    const TopoDS_Shape drill =
        BRepPrimAPI_MakeCylinder(gp_Ax2(gp_Pnt(25, 10, -1), gp_Dir(0, 0, 1)), 3.3, 17.0).Shape();
    const TopoDS_Shape body = BRepAlgoAPI_Cut(BRepPrimAPI_MakeBox(50.0, 20.0, 15.0).Shape(), drill).Shape();
    for (const double t : {1.0, 2.0, 3.0}) {
        const std::string tag = "holed block t=" + std::to_string(t);
        const Result r = shell(body, gp_Pnt(25, 10, 15), t);
        check_honest(tag, r);
        check(r.outcome.status == ops::OpOutcome::Status::Ok,
              tag + ": Ok (" + r.outcome.error_message + ")");
    }
    const Result r = shell(body, gp_Pnt(25, 10, 15), 4.0);
    check_honest("holed block t=4", r);
    if (r.outcome.status == ops::OpOutcome::Status::Ok) {
        std::fprintf(stderr, "holed block t=4: shelled on this kernel; leg not exercised\n");
        return;
    }
    const std::string& m = r.outcome.error_message;
    if (r.outcome.error_code == "OP_FAILED") {
        check(m.rfind("Shell operation failed: ", 0) == 0, "holed block t=4: prefix (" + m + ")");
        check(!r.outcome.diagnostics.empty() &&
                  r.outcome.diagnostics[0].value("code", "") == "SHELL_CONSTRUCTION_FAILED" &&
                  r.outcome.diagnostics[0].value("message", "") == m,
              "holed block t=4: SHELL_CONSTRUCTION_FAILED carries the same message");
    }
    check(has(m, "hole") && !has(m, "not support") && !has(m, "tangent"),
          "holed block t=4: hole fact, no unsupported claim (" + m + ")");
    check(has(m, "smaller thickness"), "holed block t=4: thickness advice (" + m + ")");
}

// The cause is only named when it holds: an opening away from the fillet must not
// be blamed on a hole or a tangent face, and a boss standing on the opening (an
// inner wire whose wall rises, not a hole) must not be called a hole. The boss is a
// tube bored through the body, so its wall stays connected to the kept skin and
// the refusal reaches the clause path (the tangent fact holds) instead of
// BRepOffset_NotConnectedShell, which never takes a clause.
void test_no_misattribution() {
    const Result bottom = shell(filleted_block(), gp_Pnt(25, 10, 0), 2.0);
    check_honest("open bottom of filleted block", bottom);
    const std::string& m = bottom.outcome.error_message;
    check(!has(m, "hole") && !has(m, "tangent"), "open bottom: no invented cause (" + m + ")");

    const TopoDS_Shape boss =
        BRepPrimAPI_MakeCylinder(gp_Ax2(gp_Pnt(25, 10, 15), gp_Dir(0, 0, 1)), 3.0, 5.0).Shape();
    const TopoDS_Shape bore =
        BRepPrimAPI_MakeCylinder(gp_Ax2(gp_Pnt(25, 10, -1), gp_Dir(0, 0, 1)), 1.5, 22.0).Shape();
    const TopoDS_Shape bossed =
        BRepAlgoAPI_Cut(BRepAlgoAPI_Fuse(filleted_block(), boss).Shape(), bore).Shape();
    const Result top = shell(bossed, gp_Pnt(25, 9, 15), 2.0);
    check_honest("bored boss on the opening", top);
    const std::string& b = top.outcome.error_message;
    if (top.outcome.status == ops::OpOutcome::Status::Ok) return;  // another kernel
    check(has(b, "tangent"), "bored boss: reaches the clause path (" + b + ")");
    check(!has(b, "hole"), "bored boss: not a hole (" + b + ")");
}
}  // namespace

int main() {
    try {
        test_compound_targets();
        test_tangent_fillet_opening();
        test_fillet_face_opening();
        test_through_hole_opening();
        test_hole_without_fillet();
        test_hole_refusal_keeps_thickness_advice();
        test_no_misattribution();
    } catch (const std::exception& e) {
        std::fprintf(stderr, "FAIL: exception %s\n", e.what());
        ++g_failures;
    }
    if (g_failures == 0) std::fprintf(stderr, "test_shell_named_refusals: all checks passed\n");
    return g_failures == 0 ? 0 : 1;
}
