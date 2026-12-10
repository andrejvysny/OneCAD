// test_pattern_mirror_publication.cpp — publication completeness of the
// auxiliary fuses in MirrorBody `fuseWithOriginal` and fused Linear/Circular
// patterns (batch B2). In-process, real OCCT. No framework: exit code == failure
// count.
//
// (1) Batch A routed those fuses through `checked_boolean`, which refuses a
//     BRepCheck-invalid fused result BEFORE the op's publication gate. The
//     refusal kept its GEOMETRY_INVALID code but lost the gate's §7.2 diagnostic
//     (reasonCode + shape-audit evidence). Red on 2ec11c20: diagnostics == [].
// (2) The LEGACY fused pattern published after only PlanExecutor's Tier A
//     invariant (no sliver / closed-manifold / self-interference check), so a
//     result the V2 path refuses at Tier B was published. Red on 2ec11c20:
//     legacy status Ok where V2 refuses with PUBLICATION_SLIVER_FACE.
//
// Platform note: whether OCCT's fuse of the tolerance-inflated sphere is
// BRepCheck-invalid is raw-kernel behaviour (observed here on dev OCCT, Linux
// x86-64). Those legs therefore assert the INVARIANT "a GEOMETRY_INVALID refusal
// carries reasonCode + evidence", which holds whichever stage refuses; the
// `aux_fuse_refusal` leg pins the evidence path with no Boolean verdict at all.
#include <cmath>
#include <cstdio>
#include <string>
#include <utility>
#include <vector>

#include <BRepBuilderAPI_Transform.hxx>
#include <BRepPrimAPI_MakeBox.hxx>
#include <BRepPrimAPI_MakeSphere.hxx>
#include <BRep_Builder.hxx>
#include <TopExp_Explorer.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Shape.hxx>
#include <TopoDS_Shell.hxx>
#include <TopoDS_Solid.hxx>
#include <gp_Ax2.hxx>
#include <gp_Trsf.hxx>

#include "elementmap/ElementMapPartition.h"
#include "nlohmann/json.hpp"
#include "ops/MirrorOp.h"
#include "ops/OpCommon.h"
#include "ops/OpTypes.h"
#include "ops/PatternOp.h"
#include "session/BodyStore.h"
#include "session/PlanExecutor.h"
#include "session/ShapeMetrics.h"
#include "util/Cancel.h"

using nlohmann::json;
namespace ops = onecad::ops;
namespace em = onecad::elementmap;
namespace kv = onecad::kernel::validation;
using onecad::session::BodyStore;

namespace {
int g_failures = 0;

void check(bool condition, const std::string& message) {
    if (!condition) {
        std::fprintf(stderr, "FAIL: %s\n", message.c_str());
        ++g_failures;
    }
}

struct Run {
    ops::OpOutcome outcome;
    BodyStore bodies;
};

using Executor = ops::OpOutcome (*)(ops::OpContext&, const json&, const std::string&);

// Run one op against a store holding `source` as body_src (commit validation mode).
void run_op(Run& run, Executor execute, const TopoDS_Shape& source, const json& op,
            ops::ValidationMode mode = ops::ValidationMode::CommitAuthoritative) {
    run.bodies.create("body_src", "op0", source);
    em::ElementMapPartition partition;
    std::vector<std::pair<std::string, json>> sketches;
    std::string last_sketch;
    onecad::CancelToken cancel;
    ops::OpContext ctx{run.bodies, &sketches, partition, &last_sketch, false, json::object(),
                       &cancel};
    ctx.validation_mode = mode;
    run.outcome = execute(ctx, op, op["opId"].get<std::string>());
}

json linear_pattern(double spacing, int count, bool v2) {
    json params = {{"sourceBodyId", "body_src"}, {"direction", {1, 0, 0}},
                   {"spacing", spacing},         {"count", count},
                   {"fuseResult", true}};
    if (v2) params["resultPolicyVersion"] = 2;
    return {{"opType", "LinearPattern"}, {"opId", "oplp"}, {"params", params}};
}

// The reason a refusal carries, or "" when it carries no §7.2 diagnostic.
std::string reason_of(const ops::OpOutcome& outcome) {
    for (const json& d : outcome.diagnostics) {
        if (d.value("code", "") == "GEOMETRY_INVALID") return d.value("reasonCode", "");
    }
    return "";
}

// The invariant under test (1): a GEOMETRY_INVALID refusal names its reason and
// carries the shape-audit evidence object, whichever stage refused. Whether the
// real-geometry legs refuse at all is a raw-OCCT verdict, so a published result
// is logged as "not exercised" and asserts nothing.
void check_refusal_carries_evidence(const ops::OpOutcome& outcome, const std::string& label) {
    if (outcome.status == ops::OpOutcome::Status::Ok) {
        std::fprintf(stderr, "%s: published on this platform; leg not exercised\n",
                     label.c_str());
        return;
    }
    if (outcome.error_code != "GEOMETRY_INVALID") return;
    const bool fuse_stage = outcome.error_message.find("fuse failed") != std::string::npos;
    std::fprintf(stderr, "%s: GEOMETRY_INVALID at %s stage, reasonCode '%s': %s\n",
                 label.c_str(), fuse_stage ? "fuse" : "publication", reason_of(outcome).c_str(),
                 outcome.error_message.c_str());
    const json* diagnostic = nullptr;
    for (const json& d : outcome.diagnostics) {
        if (d.value("code", "") == "GEOMETRY_INVALID") diagnostic = &d;
    }
    check(diagnostic != nullptr, label + ": GEOMETRY_INVALID refusal carries a diagnostic");
    if (!diagnostic) return;
    check(!diagnostic->value("reasonCode", "").empty(), label + ": diagnostic names a reasonCode");
    check(diagnostic->contains("evidence") && (*diagnostic)["evidence"].is_object() &&
              (*diagnostic)["evidence"].contains("brepValid") &&
              (*diagnostic)["evidence"].contains("tolerances"),
          label + ": diagnostic carries shape-audit evidence");
    check(diagnostic->value("stage", "") == "publication", label + ": stage is publication");
    if (fuse_stage) {
        check((*diagnostic)["evidence"].value("brepValid", true) == false,
              label + ": fuse-stage evidence records the BRepCheck rejection");
    }
}

// A unit sphere whose vertex/edge tolerances are inflated to `tol`: BRepCheck-valid
// and accepted as a modeling input, but its fuse with a copy offset by 0.5 mm is
// rejected by BRepCheck on this host (see the platform note above).
TopoDS_Shape inflated_sphere(double tol) {
    TopoDS_Shape s =
        BRepBuilderAPI_Transform(BRepPrimAPI_MakeSphere(1.0).Shape(), gp_Trsf(), true).Shape();
    BRep_Builder builder;
    for (TopExp_Explorer e(s, TopAbs_VERTEX); e.More(); e.Next())
        builder.UpdateVertex(TopoDS::Vertex(e.Current()), tol);
    for (TopExp_Explorer e(s, TopAbs_EDGE); e.More(); e.Next())
        builder.UpdateEdge(TopoDS::Edge(e.Current()), tol);
    return s;
}

// A solid over an OPEN shell (the unit box minus one face): BRepCheck-invalid by
// construction, independent of any Boolean.
TopoDS_Shape open_shell_solid() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1.0, 1.0, 1.0).Shape();
    BRep_Builder builder;
    TopoDS_Shell shell;
    builder.MakeShell(shell);
    int kept = 0;
    for (TopExp_Explorer f(box, TopAbs_FACE); f.More(); f.Next()) {
        if (kept++ < 5) builder.Add(shell, f.Current());
    }
    TopoDS_Solid solid;
    builder.MakeSolid(solid);
    builder.Add(solid, shell);
    return solid;
}

// (1) Deterministic leg: the rejected shape is audited under the caller's policy,
// forced to Tier A.
void test_aux_fuse_refusal_attaches_evidence() {
    ops::BooleanResult fused;
    fused.error_code = "GEOMETRY_INVALID";
    fused.error_message = "boolean produced invalid shape";
    fused.rejected_shape = open_shell_solid();
    const std::string message = "Op fuse failed: boolean produced invalid shape";
    const ops::OpOutcome refused = ops::aux_fuse_refusal(
        fused, kv::single_solid_policy("Op fused result", kv::PublicationTier::TierA), nullptr,
        message);
    check(refused.status == ops::OpOutcome::Status::Failed, "aux refusal: Failed");
    check(refused.error_code == "GEOMETRY_INVALID", "aux refusal: code unchanged");
    check(refused.error_message == message, "aux refusal: fuse-stage message kept");
    check(reason_of(refused) == "PUBLICATION_BREP_INVALID",
          "aux refusal: reasonCode PUBLICATION_BREP_INVALID, got '" + reason_of(refused) + "'");
    check_refusal_carries_evidence(refused, "aux refusal");

    // F2: the caller's commit policy is Tier B, but an already BRepCheck-rejected
    // shape is audited at Tier A — no self-interference BOP on an invalid B-Rep,
    // so the reason stays PUBLICATION_BREP_INVALID (never PUBLICATION_AUDIT_ERROR).
    const ops::OpOutcome tier_b = ops::aux_fuse_refusal(
        fused, kv::single_solid_policy("Op fused result", kv::PublicationTier::TierB), nullptr,
        message);
    check(reason_of(tier_b) == "PUBLICATION_BREP_INVALID",
          "aux refusal Tier B caller: reasonCode PUBLICATION_BREP_INVALID, got '" +
              reason_of(tier_b) + "'");
    for (const json& d : tier_b.diagnostics) {
        if (d.value("code", "") != "GEOMETRY_INVALID") continue;
        check(d.contains("evidence") &&
                  d["evidence"].value("selfInterferenceChecked", true) == false,
              "aux refusal Tier B caller: rejected shape audited at Tier A (no BOP check)");
    }
    check_refusal_carries_evidence(tier_b, "aux refusal Tier B caller");

    ops::BooleanResult failed;  // no rejected shape: the bare failure is unchanged
    failed.error_code = "OP_FAILED";
    failed.error_message = "boolean failed";
    const ops::OpOutcome bare = ops::aux_fuse_refusal(
        failed, kv::single_solid_policy("Op", kv::PublicationTier::TierA), nullptr, "m");
    check(bare.error_code == "OP_FAILED" && bare.error_message == "m" && bare.diagnostics.empty(),
          "aux refusal without a rejected shape stays bare");
}

// (1) Mirror: mirroring the X-reflected inflated sphere across x = 0.25 places the
// image 0.5 mm along +X; the fuse result is BRepCheck-invalid on this host.
void test_mirror_invalid_fuse_carries_evidence() {
    gp_Trsf reflect;
    reflect.SetMirror(gp_Ax2(gp_Pnt(0, 0, 0), gp::DX()));
    const TopoDS_Shape source =
        BRepBuilderAPI_Transform(inflated_sphere(0.3), reflect, true).Shape();
    const json op = {{"opType", "MirrorBody"},
                     {"opId", "opm"},
                     {"params",
                      {{"sourceBodyId", "body_src"},
                       {"planePoint", {0.25, 0, 0}},
                       {"planeNormal", {1, 0, 0}},
                       {"fuseWithOriginal", true}}}};
    Run run;
    run_op(run, ops::execute_mirror_body, source, op);
    check_refusal_carries_evidence(run.outcome, "mirror fused");
    if (run.outcome.status != ops::OpOutcome::Status::Ok) {
        check(!run.bodies.contains("body_opm"), "mirror fused: refused, no body published");
    }
}

// (1) Pattern, both result policies: two inflated spheres 0.5 mm apart.
void test_pattern_invalid_fuse_carries_evidence() {
    for (const bool v2 : {false, true}) {
        Run run;
        run_op(run, ops::execute_linear_pattern, inflated_sphere(0.3), linear_pattern(0.5, 2, v2));
        const std::string label = v2 ? "pattern v2 fused" : "pattern legacy fused";
        check_refusal_carries_evidence(run.outcome, label);
        if (run.outcome.status != ops::OpOutcome::Status::Ok) {
            check(!run.bodies.contains("body_oplp"), label + ": refused, no body published");
        }
    }
}

// (2) Three unit boxes at spacing 1 − 1e-6: each overlap is a 1e-6 mm strip, so
// the fused side faces carry 1e-6 mm-wide slivers (below the 1e-5 mm floor). The
// V2 path refuses at Tier B; the legacy path must reach the same verdict.
void test_legacy_fused_pattern_uses_tier_b() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1.0, 1.0, 1.0).Shape();
    Run v2;
    run_op(v2, ops::execute_linear_pattern, box, linear_pattern(1.0 - 1e-6, 3, true));
    Run legacy;
    run_op(legacy, ops::execute_linear_pattern, box, linear_pattern(1.0 - 1e-6, 3, false));
    check(reason_of(v2.outcome) == "PUBLICATION_SLIVER_FACE",
          "sliver v2: PUBLICATION_SLIVER_FACE, got '" + reason_of(v2.outcome) + "'");
    check(legacy.outcome.status == ops::OpOutcome::Status::Failed &&
              legacy.outcome.error_code == "GEOMETRY_INVALID",
          "sliver legacy: refused GEOMETRY_INVALID, got status " +
              std::to_string(static_cast<int>(legacy.outcome.status)));
    check(reason_of(legacy.outcome) == reason_of(v2.outcome),
          "sliver legacy: same Tier B reason as v2, got '" + reason_of(legacy.outcome) + "'");
    check(!legacy.bodies.contains("body_oplp"), "sliver legacy: no body published");
    check(legacy.bodies.get("body_src") && legacy.bodies.get("body_src")->geom.IsSame(box),
          "sliver legacy: source intact");
}

// (2) The legacy aggregate contract survives the gate: a DISJOINT fused legacy
// pattern still publishes one multi-solid body (V2 names it PATTERN_DISJOINT_RESULT).
void test_legacy_disjoint_fused_pattern_still_publishes() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1.0, 1.0, 1.0).Shape();
    Run run;
    run_op(run, ops::execute_linear_pattern, box, linear_pattern(2.0, 3, false));
    check(run.outcome.status == ops::OpOutcome::Status::Ok, "disjoint legacy: Ok");
    const auto* body = run.bodies.get("body_oplp");
    check(body != nullptr, "disjoint legacy: body_oplp published");
    if (body) {
        check(std::abs(onecad::session::shape_volume(body->geom) - 3.0) < 1e-9,
              "disjoint legacy: volume 3 (analytic, 1e-9)");
    }
}

// F1 (SCHEMA §7.2): a V2 fused pattern whose instances never touch is the
// recoverable PATTERN_DISJOINT_RESULT — top-level OP_FAILED, the name on ONE
// publication diagnostic with reasonCode PUBLICATION_TOO_MANY_SOLIDS + evidence.
// Checked in commit and interactive-preview modes, and through the executor's
// diagnostic bounding (no "build" placeholder may be appended).
void check_disjoint_shape(const Run& run, const TopoDS_Shape& source, const std::string& label) {
    const ops::OpOutcome& o = run.outcome;
    check(o.status == ops::OpOutcome::Status::Failed, label + ": Failed");
    check(o.error_code == "OP_FAILED", label + ": top-level OP_FAILED, got '" + o.error_code + "'");
    check(o.diagnostics.size() == 1, label + ": exactly one diagnostic");
    if (o.diagnostics.size() == 1) {
        const json& d = o.diagnostics[0];
        check(d.value("severity", "") == "error", label + ": severity error");
        check(d.value("code", "") == "PATTERN_DISJOINT_RESULT", label + ": code " + d.dump());
        check(d.value("stage", "") == "publication", label + ": stage publication");
        check(d.value("reasonCode", "") == "PUBLICATION_TOO_MANY_SOLIDS",
              label + ": reasonCode " + d.value("reasonCode", ""));
        check(d.value("message", "") == o.error_message, label + ": message mirrors the error");
        check(d.contains("evidence") && d["evidence"].is_object() &&
                  d["evidence"].value("solidCount", 0) > 1,
              label + ": evidence records the solid count");
    }
    onecad::session::CandidateResult candidate;
    candidate.status = onecad::session::CandidateResult::Status::Failed;
    candidate.error_code = o.error_code;
    candidate.error_message = o.error_message;
    candidate.diagnostics = o.diagnostics;
    const json wire = onecad::session::candidate_diagnostics(candidate);
    check(wire.size() == 1 && wire[0].value("stage", "") == "publication" &&
              wire[0].value("reasonCode", "") == "PUBLICATION_TOO_MANY_SOLIDS" &&
              wire[0].contains("evidence"),
          label + ": wire diagnostics keep the shape, no build placeholder: " + wire.dump());
    const auto* src = run.bodies.get("body_src");
    check(src && src->geom.IsSame(source), label + ": source intact");
    check(run.bodies.all().size() == 1, label + ": no body published");
}

void test_disjoint_fused_v2_pattern_shape() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1.0, 1.0, 1.0).Shape();
    const TopoDS_Shape far_box = BRepPrimAPI_MakeBox(gp_Pnt(10, 0, 0), 1.0, 1.0, 1.0).Shape();
    const json circular = {{"opType", "CircularPattern"},
                           {"opId", "opcp"},
                           {"params",
                            {{"sourceBodyId", "body_src"},
                             {"axisOrigin", {0, 0, 0}},
                             {"axisDirection", {0, 0, 1}},
                             {"count", 4},
                             {"angleDeg", 360.0},
                             {"fuseResult", true},
                             {"resultPolicyVersion", 2}}}};
    for (const auto mode :
         {ops::ValidationMode::CommitAuthoritative, ops::ValidationMode::PreviewInteractive}) {
        const std::string tag =
            mode == ops::ValidationMode::CommitAuthoritative ? " (commit)" : " (preview)";
        Run linear;
        run_op(linear, ops::execute_linear_pattern, box, linear_pattern(2.0, 3, true), mode);
        check_disjoint_shape(linear, box, "disjoint linear v2" + tag);
        Run circ;
        run_op(circ, ops::execute_circular_pattern, far_box, circular, mode);
        check_disjoint_shape(circ, far_box, "disjoint circular v2" + tag);
    }
}

}  // namespace

int main() {
    test_aux_fuse_refusal_attaches_evidence();
    test_mirror_invalid_fuse_carries_evidence();
    test_pattern_invalid_fuse_carries_evidence();
    test_legacy_fused_pattern_uses_tier_b();
    test_legacy_disjoint_fused_pattern_still_publishes();
    test_disjoint_fused_v2_pattern_shape();
    if (g_failures == 0) std::fprintf(stderr, "pattern_mirror_publication: all checks passed\n");
    return g_failures;
}
