// ShellOp.cpp — see ShellOp.h. Ports RegenerationEngine.cpp buildShell.
#include "ops/ShellOp.h"

#include <memory>
#include <optional>
#include <string>
#include <vector>

#include <BRepAdaptor_Curve.hxx>
#include <BRepAdaptor_Curve2d.hxx>
#include <BRepAdaptor_Surface.hxx>
#include <BRepCheck_Analyzer.hxx>
#include <BRepTools.hxx>
#include <BRep_Tool.hxx>
#include <BRepGProp.hxx>
#include <GProp_GProps.hxx>
#include <BRepOffsetAPI_MakeThickSolid.hxx>
#include <BRepOffset_Mode.hxx>
#include <GeomAbs_JoinType.hxx>
#include <GeomAbs_SurfaceType.hxx>
#include <Standard_Failure.hxx>
#include <TopTools_ListOfShape.hxx>
#include <TopExp.hxx>
#include <TopExp_Explorer.hxx>
#include <TopTools_IndexedDataMapOfShapeListOfShape.hxx>
#include <TopTools_MapOfShape.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Edge.hxx>
#include <TopoDS_Face.hxx>
#include <TopoDS_Wire.hxx>
#include <gp.hxx>
#include <gp_Dir.hxx>
#include <gp_Pnt2d.hxx>
#include <TopoDS_Shape.hxx>

#include "elementmap/ElementMapPartition.h"
#include "elementmap/Ladder.h"
#include "kernel/validation/GeometryPrecision.h"
#include "ops/OpCommon.h"
#include "ops/ShellOpenFacePatch.h"

namespace onecad::ops {

using nlohmann::json;
namespace em = onecad::elementmap;

namespace {

// The thickness floor now comes from the precision context —
// `GeometryPrecisionContext::authoring_resolution()`. The value is unchanged
// (1e-3 mm, RegenerationEngine.cpp:61 kMinValue); it is no longer restated here.

// The shared target body id of the op: params.targetBodyId, else the first primary
// bodyId carried by any open-face ref (all open faces live on one body).
std::string target_body_of(const json& op, const json& params) {
    const std::string pid = read_str(params, "targetBodyId");
    if (!pid.empty()) return pid;
    if (op.contains("inputs") && op["inputs"].is_array()) {
        for (const json& in : op["inputs"]) {
            if (in.is_object() && in.contains("primary") && in["primary"].is_object()) {
                const std::string bid = read_str(in["primary"], "bodyId");
                if (!bid.empty()) return bid;
            }
        }
    }
    return "";
}

const char* offset_error_name(BRepOffset_Error error) {
    switch (error) {
        case BRepOffset_NoError: return "NoError";
        case BRepOffset_UnknownError: return "UnknownError";
        case BRepOffset_BadNormalsOnGeometry: return "BadNormalsOnGeometry";
        case BRepOffset_C0Geometry: return "C0Geometry";
        case BRepOffset_NullOffset: return "NullOffset";
        case BRepOffset_NotConnectedShell: return "NotConnectedShell";
        case BRepOffset_CannotTrimEdges: return "CannotTrimEdges";
        case BRepOffset_CannotFuseVertices: return "CannotFuseVertices";
        case BRepOffset_CannotExtentEdge: return "CannotExtentEdge";
        case BRepOffset_UserBreak: return "UserBreak";
        case BRepOffset_MixedConnectivity: return "MixedConnectivity";
    }
    return "Unrecognized";
}

// Outward normal of `face` at the midpoint of its boundary `edge`. Both faces of
// a manifold edge share the edge's parameter range, so the same parameter names
// the same 3-D point on either side.
bool normal_at_edge(const TopoDS_Face& face, const TopoDS_Edge& edge, gp_Dir& normal) {
    if (BRep_Tool::Degenerated(edge) || !BRep_Tool::IsGeometric(edge)) return false;
    try {
        BRepAdaptor_Curve2d pcurve(edge, face);
        const gp_Pnt2d uv = pcurve.Value(0.5 * (pcurve.FirstParameter() + pcurve.LastParameter()));
        BRepAdaptor_Surface surface(face, false);
        gp_Pnt p;
        gp_Vec du, dv;
        surface.D1(uv.X(), uv.Y(), p, du, dv);
        const gp_Vec n = du.Crossed(dv);
        if (n.Magnitude() < gp::Resolution()) return false;
        normal = gp_Dir(n);
        if (face.Orientation() == TopAbs_REVERSED) normal.Reverse();
        return true;
    } catch (const Standard_Failure&) {
        return false;  // no pcurve on this face: the pair proves nothing
    }
}

// Measured facts about the opening that this kernel is known not to shell
// (ONECAD-243/244, residuals MC-R12/MC-R16). They only qualify a refusal's
// message: they never decide whether the build is attempted.
struct OpeningLimits {
    bool hole = false;     // an inner boundary of the opening walls DOWN into the body
    bool tangent = false;  // a kept face meets the opening tangent-continuously
    // The measured unsupported case: a PLANAR opening meeting a rounded kept face
    // tangent-continuously (the face beside a fillet). Opening the rounded face
    // itself is thickness-dependent (an r = 2 fillet face shells at t <= 0.5).
    bool planar_beside_round = false;
};

bool is_plane(const TopoDS_Face& face) {
    return BRepAdaptor_Surface(face, false).GetType() == GeomAbs_Plane;
}

bool on_inner_wire(const TopoDS_Face& face, const TopoDS_Edge& edge) {
    const TopoDS_Wire outer = BRepTools::OuterWire(face);
    for (TopExp_Explorer w(face, TopAbs_WIRE); w.More(); w.Next()) {
        if (w.Current().IsSame(outer)) continue;
        for (TopExp_Explorer e(w.Current(), TopAbs_EDGE); e.More(); e.Next()) {
            if (e.Current().IsSame(edge)) return true;
        }
    }
    return false;
}

// One open-face boundary edge against each kept face across it. A hole's wall
// lies on the material side of the opening (its centroid is below the open face);
// a boss standing on the face lies above it and is not a hole.
void classify_boundary_edge(const TopoDS_Face& open_face, const TopoDS_Edge& edge,
                            const TopTools_ListOfShape& neighbours,
                            const TopTools_MapOfShape& open_set, double angular,
                            OpeningLimits& limits) {
    gp_Dir n_open;
    if (!normal_at_edge(open_face, edge, n_open)) return;
    const bool inner = on_inner_wire(open_face, edge);
    const BRepAdaptor_Curve curve(edge);
    const gp_Pnt on_edge = curve.Value(0.5 * (curve.FirstParameter() + curve.LastParameter()));
    for (TopTools_ListIteratorOfListOfShape a(neighbours); a.More(); a.Next()) {
        if (open_set.Contains(a.Value())) continue;
        const TopoDS_Face& kept = TopoDS::Face(a.Value());
        gp_Dir n_kept;
        if (normal_at_edge(kept, edge, n_kept) && n_open.Angle(n_kept) < angular) {
            limits.tangent = true;
            if (is_plane(open_face) && !is_plane(kept)) limits.planar_beside_round = true;
        }
        if (!inner) continue;
        GProp_GProps props;
        BRepGProp::SurfaceProperties(kept, props);
        if (gp_Vec(on_edge, props.CentreOfMass()).Dot(gp_Vec(n_open)) < 0.0) limits.hole = true;
    }
}

// Never throws: the facts only qualify a refusal's message, so a classifier that
// raises yields "no facts" and can never change the refusal's code or diagnostic.
OpeningLimits opening_limits(const TopoDS_Shape& body, const TopTools_ListOfShape& open) try {
    OpeningLimits limits;
    const double angular = kernel::validation::precision_of(body).semantic_angular();
    TopTools_IndexedDataMapOfShapeListOfShape edge_faces;
    TopExp::MapShapesAndAncestors(body, TopAbs_EDGE, TopAbs_FACE, edge_faces);
    TopTools_MapOfShape open_set;
    for (TopTools_ListIteratorOfListOfShape it(open); it.More(); it.Next()) open_set.Add(it.Value());
    for (TopTools_ListIteratorOfListOfShape it(open); it.More(); it.Next()) {
        const TopoDS_Face& face = TopoDS::Face(it.Value());
        for (TopExp_Explorer e(face, TopAbs_EDGE); e.More(); e.Next()) {
            const int index = edge_faces.FindIndex(e.Current());
            if (index == 0) continue;
            classify_boundary_edge(face, TopoDS::Edge(e.Current()), edge_faces(index), open_set,
                                   angular, limits);
        }
    }
    return limits;
} catch (...) {
    return {};
}

// The measured facts, for a build that already failed or no-opped, else "". The
// text states what holds, not a cause. Only a planar opening beside a rounded
// tangent kept face is measured thickness-independent (it no-ops at every
// thickness tried, t = 0.1..3), so only it may say Shell does not support the
// opening. The other facts are thickness-dependent and keep the advice: a
// fillet-free 50x20x15 block with a 6.6 mm through hole shells up to t = 3.25
// and fails from t = 3.5, once the tube kept around the hole (radius 3.3 + t)
// meets the inner face of the side walls (10 - t from the axis); opening the
// r = 2 fillet face itself shells at t <= 0.5 and no-ops from t = 0.75.
std::string limits_clause(const OpeningLimits& limits) {
    if (!limits.tangent && !limits.hole) return "";
    std::string facts = "the selected opening ";
    if (limits.hole) facts += limits.tangent ? "is crossed by a hole and " : "is crossed by a hole";
    if (limits.tangent) facts += "is tangent-continuous to a kept face (for example a fillet)";
    if (limits.planar_beside_round) {
        return facts + "; Shell does not support this opening. Choose a different opening.";
    }
    return facts + ". Try a smaller thickness or a different opening.";
}

OpOutcome construction_refusal(BRepOffset_Error error, const std::string& clause) {
    if (error != BRepOffset_NotConnectedShell) {
        // The message starts "Shell operation failed"; the code names the kernel's own
        // construction verdict (kernel audit 2026-11-11 #9: a filleted body with a
        // through hole) and a measured known limitation, when one holds, says why.
        const std::string message =
            clause.empty() ? "Shell operation failed" : "Shell operation failed: " + clause;
        OpOutcome out = OpOutcome::fail("OP_FAILED", message);
        out.diagnostics.push_back({{"severity", "error"},
                                   {"code", "SHELL_CONSTRUCTION_FAILED"},
                                   {"message", message},
                                   {"stage", "construction"},
                                   {"evidence", {{"shell", {{"offsetError", offset_error_name(error)}}}}}});
        return out;
    }
    const std::string message =
        "Selected opening disconnects the remaining shell. Choose an opening that keeps "
        "the remaining walls connected.";
    OpOutcome out = OpOutcome::fail("OP_FAILED", message);
    out.diagnostics.push_back({{"severity", "error"},
                               {"code", "SHELL_DISCONNECTED_RETAINED_SKIN"},
                               {"message", message},
                               {"stage", "construction"}});
    return out;
}

}  // namespace

OpOutcome execute_shell(OpContext& ctx, const json& op, const std::string& op_id) {
    const json params =
        (op.contains("params") && op["params"].is_object()) ? op["params"] : json::object();

    if (std::vector<json> repairs = operation_ref_ownership_repairs(op, op_id); !repairs.empty()) {
        OpOutcome out;
        out.needs_repair = std::move(repairs);
        return out;
    }

    // --- target body (predecessor snapshot — Invariant 3) ---
    const std::string target_id = target_body_of(op, params);
    if (target_id.empty()) {
        return OpOutcome::fail("OP_FAILED", "Shell requires body input");
    }
    const session::BodyRecord* target_rec = ctx.bodies.get(target_id);
    if (!target_rec) {
        return OpOutcome::fail("REF_UNRESOLVED", "Shell target body not found: " + target_id);
    }
    const TopoDS_Shape target_shape = target_rec->geom;
    if (auto invalid = validate_modeling_body(*target_rec, "Shell", "target")) return *invalid;

    // --- thickness guard (signed '<' per RegenerationEngine.cpp:1455) ---
    double thickness = 0.0;
    std::string thickness_error;
    if (!read_scalar_strict(params, "thickness", 0.0, thickness, thickness_error)) {
        return OpOutcome::fail("OP_FAILED", thickness_error);
    }
    if (thickness <
        kernel::validation::precision_of(target_shape, thickness).authoring_resolution()) {
        return OpOutcome::fail("OP_FAILED", "Shell thickness too small");
    }

    // --- resolve each open-face ref (partition-tracked, else the ladder) ---
    OpOutcome out;
    TopTools_ListOfShape faces_to_remove;
    std::size_t face_ref_count = 0;
    std::vector<em::LadderRef> ladder_refs;  // refs that fall through to the descriptor stage

    if (op.contains("inputs") && op["inputs"].is_array()) {
        std::size_t i = 0;
        for (const json& in : op["inputs"]) {
            em::LadderRef r = em::ladder_ref_from_input(in, op_id + ".input" + std::to_string(i));
            ++i;
            if (r.kind != em::km::ElementKind::Face) continue;  // Shell removes faces only
            ++face_ref_count;

            // (1) Partition-tracked: the elementId was minted against THIS body on the
            // predecessor snapshot; its TopoKey maps straight to the current sub-face.
            // An entry owned by another body is NOT usable here — its ordinal would
            // open an arbitrary wall of the target instead (VF-M7); "" falls through.
            const std::string topo_key = em::ElementMapPartition::topokey_for_element_in_body(
                ctx.partition, r.element_id, target_id);
            if (!topo_key.empty()) {
                const TopoDS_Shape sub =
                    em::ElementMapPartition::shape_for_topokey(target_shape, topo_key);
                if (!sub.IsNull() && sub.ShapeType() == TopAbs_FACE) {
                    faces_to_remove.Append(TopoDS::Face(sub));
                    continue;
                }
            }
            // (2) Fall through to the descriptor+anchor ladder (the Fillet path).
            ladder_refs.push_back(std::move(r));
        }
    }

    if (face_ref_count == 0) {
        return OpOutcome::fail("OP_FAILED", "No valid faces for shell");
    }

    if (!ladder_refs.empty()) {
        const std::vector<em::LadderResolution> res = em::resolve_descriptor_stage(
            target_shape, target_id, ladder_refs, em::LadderEditContext{ctx.post_upstream_edit, ctx.from_zero_replay});
        for (const em::LadderResolution& r : res) {
            if (r.outcome == em::LadderOutcome::AutoBind && !r.bound_shape.IsNull() &&
                r.bound_shape.ShapeType() == TopAbs_FACE) {
                faces_to_remove.Append(TopoDS::Face(r.bound_shape));
            } else {
                // Open-face ref no longer resolves ⇒ NeedsRepair STATE (never a wrong bind).
                out.needs_repair.push_back(r.to_needs_repair_json());
            }
        }
    }
    if (!out.needs_repair.empty()) {
        return out;  // status Ok + needsRepair ⇒ PlanExecutor prepares m−1, op not applied
    }
    if (faces_to_remove.IsEmpty()) {
        return OpOutcome::fail("OP_FAILED", "No valid faces for shell");
    }

    if (ctx.cancel && ctx.cancel->cancelled()) return OpOutcome::cancelled();

    TopTools_ListOfShape open_patch;
    if (!shell_detail::expand_open_faces(target_shape, faces_to_remove, ctx.cancel, open_patch)) {
        if (ctx.cancel && ctx.cancel->cancelled()) return OpOutcome::cancelled();
        return OpOutcome::fail("OP_FAILED", "Shell could not determine the selected opening");
    }
    if (ctx.cancel && ctx.cancel->cancelled()) return OpOutcome::cancelled();

    // --- build the thick solid, keeping the builder alive for history ---
    TopoDS_Shape result;
    std::shared_ptr<BRepOffsetAPI_MakeThickSolid> builder;
    std::optional<BRepOffset_Error> construction_error;
    try {
        builder = std::make_shared<BRepOffsetAPI_MakeThickSolid>();
        // NEGATIVE offset hollows inward (legacy `-params.thickness`). Skin mode,
        // Arc joins, 1e-3 tolerance — verbatim from RegenerationEngine.cpp:1482-1485.
        builder->MakeThickSolidByJoin(target_shape, open_patch, -thickness, 1e-3,
                                      BRepOffset_Skin, Standard_False, Standard_False, GeomAbs_Arc,
                                      Standard_False);
        builder->Build();
        if (builder->IsDone()) {
            result = builder->Shape();
        } else {
            construction_error = builder->MakeOffset().Error();
        }
    } catch (const Standard_Failure& f) {
        return OpOutcome::fail("OP_FAILED",
                               std::string("Shell operation failed: ") +
                                   (f.GetMessageString() ? f.GetMessageString() : "OCCT"));
    } catch (...) {
        return OpOutcome::fail("OP_FAILED", "Shell operation failed");
    }
    if (construction_error) {
        // Classified outside the build `try`: the opening's facts can only add a clause.
        return construction_refusal(*construction_error,
                                    limits_clause(opening_limits(target_shape, open_patch)));
    }

    const kernel::validation::PublicationDecision decision = publication_decision(
        result,
        kernel::validation::single_solid_policy(
            "Shell", result_validation_tier(ctx, kernel::validation::PublicationTier::TierB)),
        ctx.cancel);
    if (ctx.cancel && ctx.cancel->cancelled()) return OpOutcome::cancelled();
    if (!decision.publishable()) {
        // e.g. a box with a Ø12 through hole builds INVALID at t = 2 on the pinned kernel: keep the
        // honest GEOMETRY_INVALID refusal and name the opening's facts when they hold.
        const std::string clause = limits_clause(opening_limits(target_shape, open_patch));
        return publication_refusal(decision, "publication",
                                   clause.empty() ? std::string() : decision.message + ": " + clause);
    }
    // OCCT 8.0.1 reports IsDone/NoError yet returns the body unchanged when the
    // open face is tangent-continuous to a fillet (ONECAD-243). A real shell
    // hollows INWARD, so it always removes material. Face growth is NOT that
    // invariant: opening five faces of a box leaves one thickened wall with the
    // input's six faces (independent review 2026-11-11), a valid plate. Measured
    // after publication so an INVALID kernel result keeps its honest refusal.
    {
        GProp_GProps in_props, out_props;
        BRepGProp::VolumeProperties(target_shape, in_props);
        BRepGProp::VolumeProperties(result, out_props);
        const double removed = in_props.Mass() - out_props.Mass();
        if (!(removed > kernel::validation::precision_of(target_shape).minimum_volume())) {
            // Measured: a planar opening beside a fillet no-ops at every thickness
            // tried (0.1 to 3 mm), so only that clause drops the thickness advice.
            const std::string clause = limits_clause(opening_limits(target_shape, open_patch));
            return OpOutcome::fail(
                "OP_FAILED",
                clause.empty()
                    ? "Shell left the body unchanged: the kernel could not build a cavity for "
                      "the selected opening and thickness. Try a different thickness or opening."
                    : "Shell left the body unchanged: " + clause);
        }
    }

    // --- publish the modified body (id preserved) + rebind partition via history ---
    ctx.bodies.create(target_id, op_id, result);
    ctx.partition.apply_history(target_id, result, *builder, out.delta, &out.needs_repair);
    out.body_events.push_back({"modified", target_id, {}});
    out.body_ids.push_back(target_id);
    return out;
}

}  // namespace onecad::ops
