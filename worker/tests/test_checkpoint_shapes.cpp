// test_checkpoint_shapes.cpp — a checkpoint stays the replay of its history whatever is
// previewed on the head or built on the checkpoint afterwards (session/PrivateShapes.h).
//
// OCCT writes into the shapes it is given. On the part below a 3 mm fillet of one block
// edge is refused and leaves a vertex tolerance of 4 mm behind; accepted fillets leave
// 1e-4 mm. A checkpoint that shares its shapes with the head hands that to the next plan.
//
// Every comparison is byte for byte against a session that replayed the same steps from
// 0. No framework: exit code == failure count.
#include <algorithm>
#include <cstdint>
#include <cstdio>
#include <sstream>
#include <string>
#include <vector>

#include <BRep_Tool.hxx>
#include <BinTools.hxx>
#include <TopAbs_ShapeEnum.hxx>
#include <TopExp.hxx>
#include <TopTools_IndexedMapOfShape.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Shape.hxx>
#include <TopoDS_Vertex.hxx>
#include <gp_Pnt.hxx>
#include <gp_Trsf.hxx>

#include "elementmap/ElementMapPartition.h"
#include "io/Checkpoint.h"
#include "nlohmann/json.hpp"
#include "protocol/Envelope.h"
#include "session/PlanExecutor.h"
#include "session/PreviewOp.h"
#include "session/PrivateShapes.h"
#include "session/Session.h"
#include "util/Cancel.h"

using nlohmann::json;
using onecad::protocol::Envelope;
using onecad::session::Session;
namespace em = onecad::elementmap;

namespace {
int g_failures = 0;
void check(bool cond, const std::string& what) {
    if (cond) return;
    std::fprintf(stderr, "FAIL: %s\n", what.c_str());
    ++g_failures;
}

constexpr const char* kEmpty =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
constexpr const char* kBody = "body_op1";

json line(const char* id, double x0, double y0, double x1, double y1) {
    return {{"id", id}, {"type", "Line"}, {"p0", {x0, y0}}, {"p1", {x1, y1}}};
}

json rect(double x0, double y0, double x1, double y1) {
    return json::array({line("e1", x0, y0, x1, y0), line("e2", x1, y0, x1, y1),
                        line("e3", x1, y1, x0, y1), line("e4", x0, y1, x0, y0)});
}

// Appends a sketch and its blind extrusion.
void add_extrusion(json& ops, const json& entities, double distance, const char* mode) {
    const std::size_t step = ops.size();
    const std::string sketch = "sk" + std::to_string(step);
    ops.push_back({{"opType", "Sketch"},
                   {"opId", "op" + std::to_string(step)},
                   {"stepIndex", step},
                   {"params",
                    {{"sketchId", sketch},
                     {"plane", {{"kind", "XY"}}},
                     {"entities", entities},
                     {"constraints", json::array()}}}});
    json params = {{"sketchId", sketch}, {"distance", distance}, {"extrudeMode", "Blind"},
                   {"booleanMode", mode}};
    if (std::string(mode) != "NewBody") params["targetBodyId"] = kBody;
    ops.push_back({{"opType", "Extrude"},
                   {"opId", "op" + std::to_string(step + 1)},
                   {"stepIndex", step + 1},
                   {"params", params}});
}

// A plate with a drilled hole and a block fused over it.
json part_ops() {
    json ops = json::array();
    add_extrusion(ops, rect(0, 0, 39, 37), 13, "NewBody");
    add_extrusion(ops,
                  json::array({{{"id", "c"}, {"type", "Circle"}, {"center", {7, 9}}, {"radius", 2}}}),
                  13, "Cut");
    add_extrusion(ops, rect(7, 12, 13, 21), 26, "Add");
    return ops;
}

// The next feature: a slot across the block and the plate below it.
json with_slot(json ops) {
    add_extrusion(ops, rect(5, 10, 30, 15), 20, "Cut");
    return ops;
}

std::string hash_of(std::size_t steps) { return "prefix_" + std::to_string(steps); }

// One document: runs plans against a session and publishes them.
class Document {
public:
    Document() { session.open("doc", 0, 3, "determinism"); }

    // Replays `ops` from 0, or only the steps after `base` on that checkpoint.
    bool prepare(const json& ops, std::size_t base = 0) {
        json steps = json::array(), hashes = json::array();
        for (std::size_t i = base; i < ops.size(); ++i) {
            steps.push_back(ops[i]);
            hashes.push_back(hash_of(i + 1));
        }
        json args = {{"jobId", ++job_}, {"documentRevision", 0}, {"workerEpoch", 3},
                     {"expectedBaseHash", base == 0 ? kEmpty : hash_of(base)},
                     {"prefixHashes", hashes}, {"targetStep", ops.size() - 1}, {"ops", steps}};
        if (base > 0) args["baseCheckpoint"] = {{"stepIndex", base - 1}, {"checkpointId", "ckpt"}};
        onecad::CancelToken cancel;
        onecad::protocol::HandlerContext ctx{cancel, [](int) {}, [](Envelope&) {}};
        const Envelope answer = onecad::session::handle_execute_plan(
            session, Envelope::request(job_, "ExecutePlan", args), ctx);
        const bool stopped = answer.result.contains("failedStep") &&
                             !answer.result["failedStep"].is_null();
        check(answer.ok.value_or(false) && !stopped, "a plan of the fixture prepares: " +
                                                        answer.result.dump().substr(0, 400));
        return answer.ok.value_or(false);
    }

    void publish(const json& ops, std::size_t base = 0) {
        if (!prepare(ops, base)) return;
        const Envelope accepted = onecad::session::handle_accept_prepared(
            session, Envelope::request(job_, "AcceptPrepared",
                                       {{"jobId", job_}, {"documentRevision", 0}, {"workerEpoch", 3}}));
        check(accepted.ok.value_or(false), "the prepared plan is accepted");
    }

    void discard() { check(session.discard_prepared(job_), "the prepared plan is discarded"); }

    bool save(std::size_t steps) {
        return onecad::io::handle_save_checkpoint(
                   session, Envelope::request(90, "SaveCheckpoint", {{"stepIndex", steps - 1}}))
            .ok.value_or(false);
    }

    bool restore(std::size_t steps) {
        return onecad::io::handle_restore_checkpoint(
                   session, Envelope::request(91, "RestoreCheckpoint",
                                              {{"stepIndex", steps - 1}, {"checkpointId", "ckpt"},
                                               {"expectedHistoryPrefixHash", hash_of(steps)},
                                               {"workerEpoch", 3}}))
            .result.value("restored", false);
    }

    TopoDS_Shape shape() const {
        const onecad::session::BodyStore bodies = session.bodies_copy();
        const onecad::session::BodyRecord* body = bodies.get(kBody);
        return body != nullptr ? body->geom : TopoDS_Shape{};
    }

    Session session;

private:
    std::uint64_t job_ = 0;
};

std::string bytes(const TopoDS_Shape& shape) {
    std::ostringstream out(std::ios::binary);
    BinTools::Write(shape, out);
    return out.str();
}

double loosest_vertex(const TopoDS_Shape& shape) {
    TopTools_IndexedMapOfShape vertices;
    TopExp::MapShapes(shape, TopAbs_VERTEX, vertices);
    double worst = 0.0;
    for (int i = 1; i <= vertices.Extent(); ++i)
        worst = std::max(worst, BRep_Tool::Tolerance(TopoDS::Vertex(vertices(i))));
    return worst;
}

// The edge of the part's body whose middle is at (x, y, z).
int edge_at(const TopoDS_Shape& body, double x, double y, double z) {
    TopTools_IndexedMapOfShape edges;
    TopExp::MapShapes(body, TopAbs_EDGE, edges);
    for (int i = 1; i <= edges.Extent(); ++i)
        if (em::ElementMapPartition::describe(edges(i)).center.Distance(gp_Pnt(x, y, z)) < 1e-6)
            return i;
    check(false, "the part has the edge the test blends");
    return 1;
}

json fillet_of(const TopoDS_Shape& body, int edge, double radius, std::size_t step) {
    TopTools_IndexedMapOfShape edges;
    TopExp::MapShapes(body, TopAbs_EDGE, edges);
    const auto evidence = em::ElementMapPartition::describe(edges(edge), body);
    const gp_Pnt at = evidence.center;
    return {{"opType", "Fillet"},
            {"opId", "op" + std::to_string(step)},
            {"stepIndex", step},
            {"inputs",
             json::array({{{"primary", {{"bodyId", kBody}, {"elementId", "el_edge"}, {"kind", "edge"}}},
                           {"intent",
                            {{"kind", "edge"},
                             {"descriptor", em::ElementMapPartition::descriptor_to_json(evidence)}}},
                           {"anchor", {{"worldPoint", {at.X(), at.Y(), at.Z()}}}}}})},
            {"params",
             {{"mode", "Fillet"}, {"radius", radius}, {"edgeIds", json::array({"el_edge"})},
              {"chainTangentEdges", false}}}};
}

// Where the 3 mm fillet is refused, and where a 0.5 mm one is accepted. The XY sketch
// plane maps (u, v) to world (-v, u).
int refused_edge(const TopoDS_Shape& body) { return edge_at(body, -9, 7, 13); }
int accepted_edge(const TopoDS_Shape& body) { return edge_at(body, -16.5, 13, 13); }

// Leaves the refused fillet's 4 mm on the head.
void preview_refused_fillet(Document& document) {
    const TopoDS_Shape body = document.shape();
    const json op = fillet_of(body, refused_edge(body), 3.0, 99);
    const Envelope answer = onecad::session::handle_preview_op(
        document.session, Envelope::request(92, "PreviewOp", {{"op", op}}));
    check(!answer.ok.value_or(true), "the 3 mm fillet of the fixture is refused");
    check(loosest_vertex(document.shape()) > 1.0, "the refused fillet writes into the head");
}

std::string replayed(const json& ops) {
    Document cold;
    cold.publish(ops);
    return bytes(cold.shape());
}

void a_preview_on_the_head_leaves_the_checkpoint_alone() {
    const json part = part_ops();
    Document warm;
    warm.publish(part);
    const std::string published = bytes(warm.shape());
    check(warm.save(part.size()), "an untouched head is saved");
    preview_refused_fillet(warm);

    check(warm.restore(part.size()), "the checkpoint restores");
    warm.publish(part, part.size());
    check(bytes(warm.shape()) == published, "the restored body is the published one");
    check(!warm.shape().IsNull(), "there is a body to compare");

    check(warm.restore(part.size()), "the checkpoint restores again");
    warm.publish(with_slot(part), part.size());
    check(bytes(warm.shape()) == replayed(with_slot(part)),
          "the next feature on the checkpoint equals a replay from 0");
}

void a_plan_on_the_checkpoint_leaves_the_checkpoint_alone() {
    const json part = part_ops();
    Document warm;
    warm.publish(part);
    const std::string published = bytes(warm.shape());
    json blended = part;
    blended.push_back(fillet_of(warm.shape(), accepted_edge(warm.shape()), 0.5, part.size()));
    check(warm.save(part.size()), "an untouched head is saved");

    // Prepared twice on one restore: the slot outlives a discarded plan.
    check(warm.restore(part.size()), "the checkpoint restores");
    if (warm.prepare(blended, part.size())) warm.discard();
    check(bytes(warm.shape()) == published, "a plan that is dropped leaves the head alone");
    warm.publish(blended, part.size());
    check(bytes(warm.shape()) == replayed(blended), "the fillet equals a replay from 0");
    check(loosest_vertex(warm.shape()) > 1e-5, "the accepted fillet loosens a vertex it keeps");

    // Undo.
    check(warm.restore(part.size()), "the checkpoint restores after the fillet");
    warm.publish(part, part.size());
    check(bytes(warm.shape()) == published, "undoing the fillet restores the published body");
}

void a_head_that_was_written_into_is_not_saved() {
    const json part = part_ops();
    Document warm;
    warm.publish(part);
    check(warm.save(part.size()), "an untouched head is saved");
    preview_refused_fillet(warm);
    check(!warm.save(part.size()), "a head the preview wrote into is refused");
    check(!warm.restore(part.size()), "and the step it would have superseded is gone");

    warm.publish(part);
    check(warm.save(part.size()) && warm.restore(part.size()), "the next replay is saved again");
}

// Bodies, bindings and owners point into one graph before and after.
void a_private_copy_is_exact_and_consistent() {
    namespace s = onecad::session;
    Document document;
    document.publish(part_ops());
    const TopoDS_Shape body = document.shape();
    TopTools_IndexedMapOfShape faces;
    TopExp::MapShapes(body, TopAbs_FACE, faces);

    s::CheckpointState state;
    state.bodies = document.session.bodies_copy();
    state.topology_owners = document.session.topology_owners_copy();
    state.bodies.create("body_twin", "op_twin", body.Moved(gp_Trsf(), true));
    state.partition.mint(kBody, "el_face", onecad::kernel::elementmap::ElementKind::Face, faces(1),
                         body);
    const s::CheckpointState own = s::with_private_shapes(state);

    const TopoDS_Shape copy = own.bodies.get(kBody)->geom;
    TopTools_IndexedMapOfShape copied;
    TopExp::MapShapes(copy, TopAbs_FACE, copied);
    check(bytes(copy) == bytes(body), "the copy has the bytes of the source");
    check(!copy.IsPartner(body) && !copied(1).IsPartner(faces(1)), "and TShapes of its own");
    check(own.bodies.get("body_twin")->geom.IsPartner(copy), "bodies that shared one still do");
    check(own.partition.find("el_face")->shape.IsEqual(copied(1)), "a binding follows its face");
    check(!state.topology_owners.entries().empty() &&
              own.topology_owners.lookup(kBody, copied(1)).producer_record_id ==
                  state.topology_owners.lookup(kBody, faces(1)).producer_record_id,
          "an owner follows its shape");
}

}  // namespace

int main() {
    a_preview_on_the_head_leaves_the_checkpoint_alone();
    a_plan_on_the_checkpoint_leaves_the_checkpoint_alone();
    a_head_that_was_written_into_is_not_saved();
    a_private_copy_is_exact_and_consistent();
    if (g_failures == 0) std::fprintf(stderr, "checkpoint_shapes: OK\n");
    return g_failures;
}
