// ElementIdentity.cpp — see ElementIdentity.h. SCHEMA §7.5.
#include "session/ElementIdentity.h"
#include "io/SourceIdentityGuard.h"

#include <cmath>
#include <limits>
#include <cstdint>
#include <optional>
#include <string>

#include <TopoDS_Shape.hxx>
#include <TopoDS_Vertex.hxx>
#include <TopExp.hxx>
#include <TopTools_IndexedMapOfShape.hxx>
#include <BRepBuilderAPI_MakeVertex.hxx>
#include <BRepExtrema_DistShapeShape.hxx>
#include <gp_Pnt.hxx>

#include "elementmap/ElementMapPartition.h"
#include "elementmap/Ladder.h"
#include "kernel/validation/GeometryPrecision.h"
#include "util/Log.h"

namespace onecad::session {

using nlohmann::json;
using protocol::Envelope;
namespace em = onecad::elementmap;

namespace {

std::string get_str(const json& o, const char* key, const std::string& dflt = "") {
    if (o.is_object() && o.contains(key) && o[key].is_string()) return o[key].get<std::string>();
    return dflt;
}

// The partition entry (if any) whose body_id==bodyId and topo_key==topo.
const em::PartitionEntry* entry_by_topokey(const em::ElementMapPartition& part,
                                           const std::string& body_id, const std::string& topo) {
    for (const em::PartitionEntry* e : part.entries_for_body(body_id)) {
        if (e->topo_key == topo) return e;
    }
    return nullptr;
}

// Anchor-fallback sanity bound (VF-M3). The unique matcher ranks candidates by
// exact point-to-sub-shape distance; without a sanity bound, a pick
// whose world point missed the body entirely still bound *something* — and that
// something got a persistent, op-referencable ElementId.
//
// The bound must be RELATIVE to the winner's own size, not absolute: a corner hit
// on a large planar face is legitimately far from that face's centre, so a fixed
// tolerance would drop exactly the picks the fallback exists to serve. Both the
// pick point and the whole candidate live inside the candidate's AABB whenever the
// pick is real, so the STRICT bound is half the bbox diagonal (`descriptor.size`).
// `kAnchorSlack = 1.0` doubles that — enough slack for a ray that lands slightly
// off-surface and for the quantized descriptor centre, while still rejecting a
// miss by a body-width. `kAnchorFloorMm` keeps a degenerate candidate (a vertex,
// whose bbox diagonal is 0) pickable at all.
constexpr double kAnchorSlack = 1.0;
constexpr double kAnchorFloorMm = 1.0;

bool anchor_within_candidate(const TopoDS_Shape& candidate, double wx, double wy, double wz) {
    const em::km::ElementDescriptor d = em::ElementMapPartition::describe(candidate);
    const double dx = d.center.X() - wx, dy = d.center.Y() - wy, dz = d.center.Z() - wz;
    const double dist = std::sqrt(dx * dx + dy * dy + dz * dz);
    return dist <= kAnchorSlack * d.size + kAnchorFloorMm;
}

TopoDS_Shape unique_anchor_subshape(const TopoDS_Shape& body, em::km::ElementKind kind,
                                    double wx, double wy, double wz) {
    const TopAbs_ShapeEnum type = kind == em::km::ElementKind::Face ? TopAbs_FACE
        : kind == em::km::ElementKind::Edge ? TopAbs_EDGE
        : kind == em::km::ElementKind::Vertex ? TopAbs_VERTEX : TopAbs_SHAPE;
    if (type == TopAbs_SHAPE) return {};
    const gp_Pnt point(wx, wy, wz);
    const TopoDS_Vertex vertex = BRepBuilderAPI_MakeVertex(point).Vertex();
    const auto precision = kernel::validation::precision_of(body);
    // Two independently tolerance-bounded candidates have overlapping distance
    // intervals until they differ by more than twice the input tolerance.
    const double tie_tolerance =
        std::max(precision.authoring_resolution(), 2.0 * precision.input_tolerance);
    double best = std::numeric_limits<double>::infinity();
    double runner_up = std::numeric_limits<double>::infinity();
    TopoDS_Shape winner;
    TopTools_IndexedMapOfShape candidates;
    TopExp::MapShapes(body, type, candidates);  // IsSame-dedupes shared topology.
    for (int index = 1; index <= candidates.Extent(); ++index) {
        try {
            const TopoDS_Shape& candidate = candidates(index);
            BRepExtrema_DistShapeShape distance(vertex, candidate);
            if (!distance.IsDone() || distance.NbSolution() == 0) return {};
            const double value = distance.Value();
            if (!std::isfinite(value)) return {};
            if (value < best) { runner_up = best; best = value; winner = candidate; }
            else if (value < runner_up) { runner_up = value; }
        } catch (const Standard_Failure&) {
            return {};
        }
    }
    if (winner.IsNull() || runner_up - best <= tie_tolerance) return {};
    return winner;
}

// Resolve a pick's shape: an explicit TopoKey is authoritative; only legacy
// picks that omit it may use a unique anchor fallback.
TopoDS_Shape resolve_pick(const TopoDS_Shape& body, const json& pick, em::km::ElementKind& kind_out,
                          std::string& topo_out) {
    if (pick.contains("topoKey") && !pick["topoKey"].is_string()) return {};
    const std::string topo = get_str(pick, "topoKey");
    if (!topo.empty()) {
        TopoDS_Shape s = em::ElementMapPartition::shape_for_topokey(body, topo);
        if (!s.IsNull()) {
            topo_out = topo;
            switch (topo[0]) {
                case 'f': kind_out = em::km::ElementKind::Face; break;
                case 'e': kind_out = em::km::ElementKind::Edge; break;
                case 'v': kind_out = em::km::ElementKind::Vertex; break;
                default: kind_out = em::km::ElementKind::Unknown; break;
            }
            return s;
        }
        return {};
    }
    // Anchor fallback (kind hint from pick.kind, default face).
    if (pick.contains("anchor") && pick["anchor"].is_object() &&
        pick["anchor"].contains("worldPoint") && pick["anchor"]["worldPoint"].is_array() &&
        pick["anchor"]["worldPoint"].size() >= 3) {
        const std::string kstr = get_str(pick, "kind", "face");
        em::km::ElementKind kind = em::ElementMapPartition::kind_from_name(kstr);
        if (kind == em::km::ElementKind::Unknown) kind = em::km::ElementKind::Face;
        const json& wp = pick["anchor"]["worldPoint"];
        if (!wp[0].is_number() || !wp[1].is_number() || !wp[2].is_number()) return {};
        const double wx = wp[0].get<double>(), wy = wp[1].get<double>(), wz = wp[2].get<double>();
        if (!std::isfinite(wx) || !std::isfinite(wy) || !std::isfinite(wz)) return {};
        TopoDS_Shape s = unique_anchor_subshape(body, kind, wx, wy, wz);
        // Deliberately NOT routed through the §10 descriptor ladder's 0.85 gate: the
        // ladder scores a REMEMBERED descriptor against candidates, while this pick
        // carries only a world point, and a corner hit would score far below 0.85 on
        // its own face. The proportional veto is the right shape of test here.
        if (!s.IsNull() && anchor_within_candidate(s, wx, wy, wz)) {
            kind_out = kind;
            topo_out = em::ElementMapPartition::topokey_for_shape(body, s, kind);
            return s;
        }
    }
    return TopoDS_Shape();
}

struct PublishedRead {
    std::optional<PublishedStateSnapshot> state;
    std::optional<Envelope> error;
};

PublishedRead published_for(Session& session, const Envelope& req, const char* verb,
                            bool snapshot_required) {
    std::optional<std::uint64_t> requested;
    if (req.args.contains("snapshotId")) {
        if (!req.args["snapshotId"].is_number_unsigned()) {
            return {{}, Envelope::error_response(
                            req.id, protocol::ErrorInfo{"PROTOCOL_ERROR",
                                                        std::string(verb) +
                                                            ": snapshotId must be u64",
                                                        false})};
        }
        requested = req.args["snapshotId"].get<std::uint64_t>();
    } else if (snapshot_required) {
        return {{}, Envelope::error_response(
                        req.id, protocol::ErrorInfo{"PROTOCOL_ERROR",
                                                    std::string(verb) +
                                                        ": snapshotId is required",
                                                    false})};
    }
    std::uint64_t head = 0;
    auto state = session.published_state_at(requested, &head);
    if (state) return {std::move(state), {}};
    return {{}, Envelope::error_response(
                    req.id,
                    protocol::ErrorInfo{"REF_UNRESOLVED", std::string(verb) + ": stale snapshot",
                                        false,
                                        json{{"requested", *requested},
                                             {"head", head}}})};
}

json acquire_ids(const PublishedStateSnapshot& state, const std::string& body_id,
                 const json& picks) {
    json ids = json::array();
    const BodyRecord* body = state.bodies.get(body_id);
    if (!body || !picks.is_array()) return ids;
    for (const json& pick : picks) {
        em::km::ElementKind kind = em::km::ElementKind::Unknown;
        std::string topo;
        TopoDS_Shape sub = resolve_pick(body->geom, pick, kind, topo);
        if (sub.IsNull()) {
            // The pick is DROPPED from the batch, and Rust then refuses the whole
            // promotion as mismatched ("Selection is out of date"). Say WHY here —
            // stderr only (stdout carries frames): which key was asked for, what
            // kind hint it carried, and whether the anchor fallback even had a
            // world point to try.
            const bool anchored = pick.contains("anchor") && pick["anchor"].is_object() &&
                                  pick["anchor"].contains("worldPoint");
            WLOG_WARN(
                "ref_identity verb=AcquireElementIds snapshot=%llu body=%s topoKey=%s kind=%s "
                "anchor=%s outcome=unresolved",
                static_cast<unsigned long long>(state.snapshot_id), body_id.c_str(),
                get_str(pick, "topoKey").c_str(), get_str(pick, "kind", "").c_str(),
                anchored ? "present" : "absent");
            continue;
        }
        const em::PartitionEntry* held = entry_by_topokey(state.partition, body_id, topo);
        const std::string kind_name = em::ElementMapPartition::kind_name(kind);
        WLOG_DEBUG(
            "ref_identity verb=AcquireElementIds snapshot=%llu body=%s topoKey=%s kind=%s "
            "directHit=%s elementId=%s outcome=resolved",
            static_cast<unsigned long long>(state.snapshot_id), body_id.c_str(), topo.c_str(),
            kind_name.c_str(), held ? "true" : "false", held ? held->element_id.c_str() : "");
        json descriptor = em::ElementMapPartition::descriptor_to_json(
            em::ElementMapPartition::describe(sub, body->geom));
        // SCHEMA §7.3 Hole (ONECAD-361): an element one point of a multi-point
        // Hole created carries its producer slot, so the ref Rust freezes from
        // this evidence can never be scored against a congruent sibling hole.
        const OriginClaim origin = state.topology_owners->lookup(body_id, sub);
        if (origin.state == OriginState::Known && !origin.slot.empty() &&
            origin.scope == SlotScope::Point) {
            descriptor["originSlot"] = {{"recordId", origin.producer_record_id},
                                        {"slot", origin.slot}};
        } else if (origin.state == OriginState::Known && !origin.slot.empty() &&
                   origin.scope == SlotScope::Generator) {
            // SCHEMA §7.5: Extrude-generated element; evidence for the gated
            // generator-slot narrowing, never identity.
            descriptor["generatorSlot"] = {{"recordId", origin.producer_record_id},
                                           {"slot", origin.slot}};
        }
        json entry = {{"topoKey", topo},
                      {"kind", kind_name},
                      {"bodyId", body_id},
                      {"elementId", held ? held->element_id : ""},
                      {"descriptor", std::move(descriptor)}};
        const auto claim = state.topology_owners->source_ledger().lookup(body_id, sub);
        const auto critical = held ? state.topology_owners->source_ledger().bound(held->element_id) : nullptr;
        if (critical && (!claim || !io::source_identity_matches(*critical, io::source_identity_json(*claim)))) {
            continue;
        }
        if (claim && (!held || critical)) {
            const auto certificate = io::source_identity_json(*claim);
            if (certificate.is_null()) continue;
            entry["importSourceIdentity"] = certificate;
        }
        if (pick.contains("anchor")) entry["anchor"] = pick["anchor"];
        ids.push_back(std::move(entry));
    }
    return ids;
}

bool parse_binding(const json& raw, ElementBindingInput& out) {
    if (!raw.is_object() || (io::contains_source_identity(raw) && !raw.contains("importSourceIdentity")))
        return false;
    for (const char* key : {"bodyId", "topoKey", "elementId", "kind"}) {
        if (!raw.contains(key) || !raw[key].is_string()) return false;
    }
    if (raw.contains("anchor") && !raw["anchor"].is_object() && !raw["anchor"].is_null())
        return false;
    out.body_id = raw["bodyId"].get<std::string>();
    out.topo_key = raw["topoKey"].get<std::string>();
    out.element_id = raw["elementId"].get<std::string>();
    out.kind = raw["kind"].get<std::string>();
    out.anchor = raw.contains("anchor") ? raw["anchor"] : json(nullptr);
    if (raw.contains("importSourceIdentity")) out.import_source_identity = raw["importSourceIdentity"];
    return true;
}

json bound_json(const std::vector<BoundElement>& bound) {
    json result = json::array();
    for (const auto& entry : bound) {
        result.push_back(json{{"bodyId", entry.body_id},
                              {"topoKey", entry.topo_key},
                              {"elementId", entry.element_id},
                              {"kind", entry.kind}});
    }
    return result;
}

json query_by_id(const em::ElementMapPartition& part, const std::string& element_id) {
    const em::PartitionEntry* entry = part.find(element_id);
    WLOG_DEBUG("ref_identity verb=QueryElement lane=direct elementId=%s directHit=%s outcome=%s",
               element_id.c_str(), entry ? "true" : "false", entry ? "present" : "unresolved");
    if (!entry) return json{{"elementId", element_id}, {"present", false}};
    return json{{"elementId", element_id},
                {"topoKey", entry->topo_key},
                {"bodyId", entry->body_id},
                {"kind", em::ElementMapPartition::kind_name(entry->kind)},
                {"descriptor", em::ElementMapPartition::descriptor_to_json(entry->descriptor)},
                {"anchor", entry->anchor.is_null() ? json::object() : entry->anchor},
                {"present", true}};
}

json query_by_topokey(const PublishedStateSnapshot& state, const json& args) {
    const std::string topo = get_str(args, "topoKey");
    const std::string body_id = get_str(args, "bodyId");
    const BodyRecord* body = state.bodies.get(body_id);
    if (!body || topo.empty()) {
        WLOG_DEBUG("ref_identity verb=QueryElement lane=topo body=%s topoKey=%s outcome=unresolved",
                   body_id.c_str(), topo.c_str());
        return json{{"present", false}};
    }
    TopoDS_Shape sub = em::ElementMapPartition::shape_for_topokey(body->geom, topo);
    if (sub.IsNull()) {
        WLOG_DEBUG("ref_identity verb=QueryElement lane=topo body=%s topoKey=%s outcome=unresolved",
                   body_id.c_str(), topo.c_str());
        return json{{"present", false}};
    }
    const em::PartitionEntry* held = entry_by_topokey(state.partition, body_id, topo);
    WLOG_DEBUG(
        "ref_identity verb=QueryElement lane=topo body=%s topoKey=%s directHit=%s outcome=present",
        body_id.c_str(), topo.c_str(), held ? "true" : "false");
    const auto kind = em::ElementMapPartition::kind_from_name(
        topo[0] == 'f' ? "face" : topo[0] == 'e' ? "edge" : topo[0] == 'v' ? "vertex" : "");
    return json{{"elementId", held ? held->element_id : ""},
                {"topoKey", topo},
                {"bodyId", body_id},
                {"kind", em::ElementMapPartition::kind_name(kind)},
                {"descriptor", em::ElementMapPartition::descriptor_to_json(
                                   em::ElementMapPartition::describe(sub, body->geom))},
                {"present", true}};
}

json missing_body_resolution(const json& ref, const std::string& ref_id,
                             const std::string& element_id, const std::string& body_id) {
    // No `bodyId` echo here: SCHEMA §7.5 echoes the body candidates were enumerated
    // FROM, and this branch exists precisely because there was none.
    return json{{"refId", ref_id},
                {"outcome", "needsRepair"},
                {"needsRepair",
                 json{{"refId", ref_id},
                      {"elementId", element_id},
                      {"ladderFailed", "descriptor"},
                      {"reason", "no-candidates"},
                      {"scoringVersion", em::kResolverVersion},
                      {"candidates", json::array()},
                      {"anchor", ref.contains("anchor") ? ref["anchor"] : json::object()},
                      {"uiLabel", "referenced body not found: " + body_id}}}};
}

json ladder_resolution(const PublishedStateSnapshot& state, const json& ref,
                       const std::string& ref_id, const std::string& element_id,
                       const std::string& body_id, const TopoDS_Shape& body,
                       const em::LadderEditContext& edit) {
    em::LadderRef ladder_ref = em::ladder_ref_from_input(ref, ref_id);
    if (ladder_ref.element_id.empty()) ladder_ref.element_id = element_id;
    // The dry run narrows by `originSlot` exactly as regen does (PlanExecutor
    // `resolve_input_refs`), so a repair dialog never offers a sibling hole.
    em::CandidateFilter filter;
    if (!ladder_ref.origin_slot.empty()) {
        filter = origin_slot_filter(*state.topology_owners, body_id, ladder_ref.origin_record_id,
                                    ladder_ref.origin_slot);
    } else if (!ladder_ref.generator_slot.empty()) {
        filter = generator_slot_filter(*state.topology_owners, body_id,
                                       ladder_ref.generator_record_id, ladder_ref.generator_slot);
    }
    // SCHEMA §7.5 `editContext`: the same §10 descriptor-tie veto ExecutePlan
    // applies to a ref owned by a step after `editedFrom` (ONECAD-537).
    const auto results = em::resolve_descriptor_stage(body, body_id, {ladder_ref}, edit, filter);
    const em::LadderResolution* result = results.empty() ? nullptr : &results[0];
    WLOG_DEBUG(
        "ref_identity verb=ResolveRefs refId=%s elementId=%s body=%s lane=descriptor "
        "postEdit=%s candidates=%zu outcome=%s reason=%s score=%.6f margin=%.6f topoKey=%s",
        ref_id.c_str(), element_id.c_str(), body_id.c_str(),
        edit.post_upstream_edit ? "true" : "false", result ? result->candidates.size() : 0,
        result && result->outcome == em::LadderOutcome::AutoBind ? "autoBind" : "needsRepair",
        result ? result->reason.c_str() : "no-result", result ? result->score : 0.0,
        result ? result->margin : 0.0, result ? result->bound_topo_key.c_str() : "");
    if (results.empty() || results[0].outcome != em::LadderOutcome::AutoBind) {
        return json{{"refId", ref_id},
                    {"bodyId", body_id},
                    {"outcome", "needsRepair"},
                    {"needsRepair", results.empty() ? json::object()
                                                     : results[0].to_needs_repair_json()}};
    }
    const em::PartitionEntry* held =
        entry_by_topokey(state.partition, body_id, results[0].bound_topo_key);
    return json{{"refId", ref_id},
                {"bodyId", body_id},
                {"outcome", "autoBind"},
                {"elementId", held ? held->element_id : ""},
                {"topoKey", results[0].bound_topo_key},
                {"score", results[0].score},
                {"margin", results[0].margin}};
}

json resolve_certified_source(const PublishedStateSnapshot& state, const json& ref,
                              const json& primary, const std::string& ref_id) {
    const std::string body_id = get_str(primary, "bodyId");
    const std::string element_id = get_str(primary, "elementId");
    const auto& source = state.topology_owners->source_ledger();
    const auto* row = source.resolve(body_id, ref["importSourceIdentity"]);
    const BodyRecord* body = state.bodies.get(body_id);
    if (get_str(primary, "kind") != "face" || element_id.empty() || !row || !body)
        return missing_body_resolution(ref, ref_id, element_id, body_id);
    if (!source.compatible(element_id, *row->birth))
        return missing_body_resolution(ref, ref_id, element_id, body_id);
    const auto bound = source.bound(element_id);
    if (bound && !io::source_identity_matches(*bound, ref["importSourceIdentity"]))
        return missing_body_resolution(ref, ref_id, element_id, body_id);
    const auto* entry = state.partition.find(element_id);
    if (entry && (entry->body_id != body_id || entry->kind != em::km::ElementKind::Face ||
                  !entry->shape.IsEqual(row->live_face)))
        return missing_body_resolution(ref, ref_id, element_id, body_id);
    if (state.partition.has_competing_shape(element_id, row->live_face))
        return missing_body_resolution(ref, ref_id, element_id, body_id);
    const auto topo = em::ElementMapPartition::topokey_for_shape(body->geom, row->live_face, em::km::ElementKind::Face);
    if (topo.empty()) return missing_body_resolution(ref, ref_id, element_id, body_id);
    if (entry && bound) return {{"refId", ref_id}, {"bodyId", body_id}, {"outcome", "unchanged"},
                       {"elementId", element_id}, {"topoKey", topo}};
    return {{"refId", ref_id}, {"bodyId", body_id}, {"outcome", "autoBind"},
            {"elementId", ""}, {"topoKey", topo}, {"score", 1.0}, {"margin", 1.0}};
}

json resolve_one(const PublishedStateSnapshot& state, const json& ref,
                 const em::LadderEditContext& edit) {
    const std::string ref_id = get_str(ref, "refId");
    const json primary = ref.contains("primary") && ref["primary"].is_object()
                             ? ref["primary"]
                             : json::object();
    const std::string element_id = get_str(primary, "elementId");
    if (ref.contains("importSourceIdentity")) return resolve_certified_source(state, ref, primary, ref_id);
    if (io::contains_source_identity(ref) || state.topology_owners->source_ledger().bound(element_id))
        return missing_body_resolution(ref, ref_id, element_id, get_str(primary, "bodyId"));
    if (!element_id.empty()) {
        if (const em::PartitionEntry* entry = state.partition.find(element_id)) {
            WLOG_DEBUG(
                "ref_identity verb=ResolveRefs refId=%s elementId=%s lane=direct directHit=true "
                "outcome=unchanged topoKey=%s",
                ref_id.c_str(), element_id.c_str(), entry->topo_key.c_str());
            return json{{"refId", ref_id},
                        {"bodyId", entry->body_id},
                        {"outcome", "unchanged"},
                        {"elementId", element_id},
                        {"topoKey", entry->topo_key}};
        }
        WLOG_DEBUG(
            "ref_identity verb=ResolveRefs refId=%s elementId=%s lane=direct directHit=false "
            "outcome=fallback",
            ref_id.c_str(), element_id.c_str());
    }
    const std::string body_id = get_str(primary, "bodyId");
    const BodyRecord* body = state.bodies.get(body_id);
    if (!body) {
        WLOG_DEBUG(
            "ref_identity verb=ResolveRefs refId=%s elementId=%s body=%s lane=descriptor "
            "candidates=0 outcome=needsRepair reason=body-missing",
            ref_id.c_str(), element_id.c_str(), body_id.c_str());
        return missing_body_resolution(ref, ref_id, element_id, body_id);
    }
    return ladder_resolution(state, ref, ref_id, element_id, body_id, body->geom, edit);
}

// OPTIONAL `editContext` (SCHEMA §7.5, ONECAD-537). Absent ⇒ no context, byte for
// byte the pre-537 dry run. `postUpstreamEdit: true` declares that every ref here
// carries an anchor authored before an upstream content edit the head reflects, so
// the §10 descriptor-tie veto applies to all of them. Unlike `ExecutePlan`'s
// `editedFrom` (tolerated as absent when malformed, §7.2), a PRESENT malformed
// value is refused: this field only ever makes the ladder stricter, and reading it
// as absent would silently re-enable the anchor tie-break.
std::optional<em::LadderEditContext> resolve_edit_context(const json& args) {
    em::LadderEditContext edit;
    if (!args.contains("editContext")) return edit;
    const json& context = args["editContext"];
    if (!context.is_object()) return std::nullopt;
    if (!context.contains("postUpstreamEdit")) return edit;
    if (!context["postUpstreamEdit"].is_boolean()) return std::nullopt;
    edit.post_upstream_edit = context["postUpstreamEdit"].get<bool>();
    return edit;
}

}  // namespace

Envelope handle_acquire_element_ids(Session& session, const Envelope& req) {
    PublishedRead published = published_for(session, req, "AcquireElementIds", false);
    if (published.error) return std::move(*published.error);
    const std::string body_id = get_str(req.args, "bodyId");
    if (!published.state->bodies.get(body_id)) {
        return Envelope::error_response(
            req.id, protocol::ErrorInfo{"REF_UNRESOLVED", "AcquireElementIds: body not found: " + body_id,
                                        /*retriable=*/false});
    }
    const json picks = req.args.value("picks", json::array());
    if (io::contains_source_identity(picks)) {
        return Envelope::error_response(req.id, protocol::ErrorInfo{
            "REF_UNRESOLVED", "AcquireElementIds: import source identity unavailable", false});
    }
    WLOG_DEBUG("ref_identity verb=AcquireElementIds snapshot=%llu body=%s picks=%zu",
               static_cast<unsigned long long>(published.state->snapshot_id), body_id.c_str(),
               picks.is_array() ? picks.size() : 0);
    json ids = acquire_ids(*published.state, body_id, picks);
    std::vector<ElementBindingInput> critical;
    for (const auto& row : ids) {
        if (!row.contains("importSourceIdentity") || get_str(row, "elementId").empty()) continue;
        ElementBindingInput binding;
        if (!parse_binding(row, binding)) {
            return Envelope::error_response(req.id, protocol::ErrorInfo{
                "REF_UNRESOLVED", "AcquireElementIds: invalid critical binding", false});
        }
        critical.push_back(std::move(binding));
    }
    if (!critical.empty()) {
        auto bound = session.bind_element_ids(published.state->snapshot_id, critical);
        if (!bound.ok) return Envelope::error_response(req.id, std::move(bound.error));
    }
    return Envelope::ok_response(req.id, json{{"ids", std::move(ids)}});
}

Envelope handle_bind_element_ids(Session& session, const Envelope& req) {
    if (!req.args.contains("snapshotId") || !req.args["snapshotId"].is_number_unsigned() ||
        !req.args.contains("bindings") || !req.args["bindings"].is_array()) {
        WLOG_DEBUG(
            "ref_identity verb=BindElementIds requested=invalid head=%llu batch=invalid "
            "outcome=rejected reason=malformed-args",
            static_cast<unsigned long long>(session.current_snapshot_id()));
        return Envelope::error_response(
            req.id, protocol::ErrorInfo{"PROTOCOL_ERROR",
                                        "BindElementIds: snapshotId and bindings are required",
                                        false});
    }
    std::vector<ElementBindingInput> bindings;
    for (const json& raw : req.args["bindings"]) {
        ElementBindingInput binding;
        if (!parse_binding(raw, binding)) {
            WLOG_DEBUG(
                "ref_identity verb=BindElementIds requested=%llu head=%llu batch=%zu "
                "outcome=rejected reason=malformed-binding",
                static_cast<unsigned long long>(req.args["snapshotId"].get<std::uint64_t>()),
                static_cast<unsigned long long>(session.current_snapshot_id()),
                req.args["bindings"].size());
            return Envelope::error_response(
                req.id, protocol::ErrorInfo{"PROTOCOL_ERROR",
                                            "BindElementIds: malformed binding", false});
        }
        bindings.push_back(std::move(binding));
    }
    const auto snapshot = req.args["snapshotId"].get<std::uint64_t>();
    BindElementsOutcome outcome = session.bind_element_ids(snapshot, bindings);
    if (!outcome.ok) return Envelope::error_response(req.id, std::move(outcome.error));
    return Envelope::ok_response(req.id, json{{"bound", bound_json(outcome.bound)}});
}

static Envelope source_query_response(const PublishedStateSnapshot& state, const Envelope& req,
                                      json result) {
    if (!result.value("present", false)) return Envelope::ok_response(req.id, std::move(result));
    const std::string body_id = get_str(result, "bodyId");
    const std::string element_id = get_str(result, "elementId");
    const BodyRecord* body = state.bodies.get(body_id);
    if (!body) return Envelope::ok_response(req.id, std::move(result));
    const auto shape = em::ElementMapPartition::shape_for_topokey(body->geom, get_str(result, "topoKey"));
    const auto& ledger = state.topology_owners->source_ledger();
    const auto claim = ledger.lookup(body_id, shape);
    const auto critical = ledger.bound(element_id);
    if (critical && (!claim || !io::source_identity_matches(*critical, io::source_identity_json(*claim)))) {
        return Envelope::error_response(req.id, protocol::ErrorInfo{
            "REF_UNRESOLVED", "QueryElement: critical source identity is unavailable", false});
    }
    if (claim && critical) {
        const auto certificate = io::source_identity_json(*claim);
        if (certificate.is_null()) return Envelope::error_response(req.id, protocol::ErrorInfo{
            "REF_UNRESOLVED", "QueryElement: source identity is invalid", false});
        result["importSourceIdentity"] = certificate;
    }
    return Envelope::ok_response(req.id, std::move(result));
}

Envelope handle_query_element(Session& session, const Envelope& req) {
    if (io::contains_source_identity(req.args)) {
        return Envelope::error_response(req.id, protocol::ErrorInfo{
            "REF_UNRESOLVED", "QueryElement: import source identity unavailable", false});
    }
    PublishedRead published = published_for(session, req, "QueryElement", false);
    if (published.error) return std::move(*published.error);
    if (req.args.contains("elementId") && req.args["elementId"].is_string()) {
        return source_query_response(*published.state, req, query_by_id(
            published.state->partition, req.args["elementId"].get<std::string>()));
    }
    return source_query_response(*published.state, req, query_by_topokey(*published.state, req.args));
}

Envelope handle_resolve_refs(Session& session, const Envelope& req) {
    const std::optional<em::LadderEditContext> edit = resolve_edit_context(req.args);
    if (!edit) {
        return Envelope::error_response(
            req.id, protocol::ErrorInfo{"PROTOCOL_ERROR",
                                        "ResolveRefs: editContext must be an object whose "
                                        "postUpstreamEdit is a boolean",
                                        false});
    }
    PublishedRead published = published_for(session, req, "ResolveRefs", false);
    if (published.error) return std::move(*published.error);
    json resolutions = json::array();
    const json refs = req.args.value("refs", json::array());
    // SCHEMA §7.5: every resolution carries the exact snapshot it was computed
    // against and the document revision of that head. The client caches candidates
    // by {revision, snapshotId, refId} and may promote TopoKeys ONLY against the
    // echoed snapshot — so the echo has to come from the state the ladder actually
    // ran on, never from what the CALLER believed the head was.
    const std::uint64_t snapshot_id = published.state->snapshot_id;
    const std::uint64_t revision = session.head_stamp().document_revision;
    if (refs.is_array()) {
        for (const json& ref : refs) {
            json resolution = resolve_one(*published.state, ref, *edit);
            resolution["snapshotId"] = snapshot_id;
            resolution["revision"] = revision;
            resolutions.push_back(std::move(resolution));
        }
    }
    return Envelope::ok_response(req.id, json{{"resolutions", std::move(resolutions)}});
}

}  // namespace onecad::session
