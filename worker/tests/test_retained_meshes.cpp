// test_retained_meshes.cpp — a body is meshed once per plan, and one mesh is one
// mesher pass (session/RetainedMeshes.h, tess/Tessellate.cpp).
//
// ExecutePlan omits a blob over the transport limits; the `Tessellate` that follows
// the accept used to mesh the same body again. The omitted mesh is now held for that
// one request. What is asserted: the reply bytes are those of a fresh Tessellate, a
// held mesh is handed out exactly once and only for the request it was built for, and
// nothing outlives a discard, the next plan, or the session.
//
// A held mesh is told apart from a new one by planting a marker blob: only the reuse
// path can answer with it.
//
// No test framework: exit code == failure count.
#include <cstdio>
#include <string>
#include <utility>
#include <vector>

#include <BRepBndLib.hxx>
#include <BRepBuilderAPI_Copy.hxx>
#include <BRepBuilderAPI_MakeEdge.hxx>
#include <BRepBuilderAPI_MakeFace.hxx>
#include <BRepBuilderAPI_MakeWire.hxx>
#include <BRepFilletAPI_MakeFillet.hxx>
#include <BRepMesh_IncrementalMesh.hxx>
#include <BRepPrimAPI_MakeBox.hxx>
#include <BRepPrimAPI_MakeCone.hxx>
#include <BRepPrimAPI_MakeCylinder.hxx>
#include <BRepPrimAPI_MakePrism.hxx>
#include <BRepPrimAPI_MakeSphere.hxx>
#include <BRepPrimAPI_MakeTorus.hxx>
#include <BRepAlgoAPI_Cut.hxx>
#include <BRepAlgoAPI_Fuse.hxx>
#include <BRep_Builder.hxx>
#include <BRep_Tool.hxx>
#include <Bnd_Box.hxx>
#include <IMeshTools_Parameters.hxx>
#include <Poly_Triangulation.hxx>
#include <TopExp.hxx>
#include <TopLoc_Location.hxx>
#include <TopTools_IndexedMapOfShape.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Compound.hxx>
#include <gp_Ax2.hxx>
#include <gp_Ax3.hxx>
#include <gp_Circ.hxx>
#include <gp_Pln.hxx>
#include <gp_Vec.hxx>

#include "nlohmann/json.hpp"
#include "protocol/Dispatcher.h"
#include "protocol/Envelope.h"
#include "protocol/Limits.h"
#include "session/PlanExecutor.h"
#include "session/RetainedMeshes.h"
#include "session/ScratchJob.h"
#include "session/Session.h"
#include "session/Tessellate.h"
#include "tess/Tessellate.h"
#include "util/Cancel.h"

using nlohmann::json;
using onecad::CancelToken;
using onecad::protocol::Envelope;
using onecad::protocol::HandlerContext;
using onecad::session::MeshKey;
using onecad::session::RetainedMeshes;
using onecad::session::ScratchJob;
using onecad::session::Session;
using onecad::tess::BodyMesh;

namespace {

int g_failures = 0;
constexpr std::uint64_t kEpoch = 3;
const std::string kBody = "body_big";

#define CHECK(cond, ...)                                                          \
    do {                                                                          \
        if (!(cond)) {                                                            \
            std::fprintf(stderr, "FAIL %s:%d: %s | ", __FILE__, __LINE__, #cond); \
            std::fprintf(stderr, __VA_ARGS__);                                    \
            std::fprintf(stderr, "\n");                                           \
            ++g_failures;                                                         \
        }                                                                         \
    } while (0)

// Curved enough for a Fine blob over the 1 MiB chunk limit.
TopoDS_Shape dense_shape() {
    const BRep_Builder builder;
    TopoDS_Compound group;
    builder.MakeCompound(group);
    builder.Add(group, BRepPrimAPI_MakeTorus(50, 20).Shape());
    builder.Add(group, BRepPrimAPI_MakeSphere(20).Shape());
    return group;
}

// A session whose head holds `shape`, published through a prepared job.
void open_with_body(Session& session, const TopoDS_Shape& shape, RetainedMeshes retained = {}) {
    session.open("doc", 0, kEpoch, "determinism");
    ScratchJob seed;
    seed.job_id = 7;
    seed.bodies.create(kBody, "op_big", shape);
    seed.history_prefix_hash = "h_head";
    seed.prepared_snapshot_id = 1;
    seed.retained_meshes = std::move(retained);
    session.store_prepared(std::move(seed));
    CHECK(session.accept_prepared(7, 0, kEpoch).ok, "seeding the head");
}

// An incremental plan with no ops: it only meshes what the head already has.
Envelope mesh_only_plan(Session& session, std::uint64_t job_id, json tessellate) {
    CancelToken never;
    HandlerContext ctx{never, [](int) {}, [](Envelope&) {}};
    json args = {{"jobId", job_id},
                 {"documentRevision", 0},
                 {"workerEpoch", kEpoch},
                 {"expectedBaseHash", "h_head"},
                 {"prefixHashes", json::array()},
                 {"targetStep", 0},
                 {"ops", json::array()}};
    if (!tessellate.is_null()) args["artifacts"] = {{"tessellate", std::move(tessellate)}};
    return onecad::session::handle_execute_plan(
        session, Envelope::request(job_id, "ExecutePlan", args), ctx);
}

const json kFineWithEdges = {{"lod", "fine"}, {"includeEdges", true}};

Envelope tessellate(Session& session, const std::string& lod = "fine", bool include_edges = true) {
    return onecad::session::handle_tessellate(
        session, Envelope::request(99, "Tessellate",
                                   json{{"bodyIds", json::array({kBody})},
                                        {"lod", lod},
                                        {"includeEdges", include_edges}}));
}

std::vector<std::uint8_t> blob_of(const Envelope& reply) {
    CHECK(reply.ok.value_or(false) && reply.result["meshes"].size() == 1, "Tessellate failed");
    return reply.out_bin;
}

BodyMesh marker() {
    BodyMesh mesh;
    mesh.body_id = kBody;
    mesh.blob = {1, 2, 3, 4};
    mesh.triangle_count = 1;
    mesh.ok = true;
    return mesh;
}

MeshKey key_for(const TopoDS_Shape& shape) {
    MeshKey key;
    key.shape = shape;
    key.body_id = kBody;
    key.lod = "fine";
    return key;
}

RetainedMeshes holding_marker(const TopoDS_Shape& shape) {
    RetainedMeshes held;
    CHECK(held.keep(key_for(shape), marker()), "the marker must fit");
    return held;
}

bool is_marker(const Envelope& reply) { return blob_of(reply) == marker().blob; }

// ── the flow Rust drives ────────────────────────────────────────────────────

void test_an_omitted_mesh_answers_the_next_fetch() {
    Session session;
    open_with_body(session, dense_shape());
    const Envelope fresh = tessellate(session);
    CHECK(fresh.out_bin.size() > onecad::protocol::kChunkSize, "the body is only %zu bytes",
          fresh.out_bin.size());

    const Envelope plan = mesh_only_plan(session, 8, kFineWithEdges);
    CHECK(plan.ok.value_or(false) && plan.out_bin.empty(), "the blob must not ride the reply");
    CHECK(!session.has_retained_meshes(), "held before the plan was accepted");
    CHECK(session.accept_prepared(8, 0, kEpoch).ok, "accept");
    CHECK(session.has_retained_meshes(), "the omitted mesh was thrown away");

    const Envelope fetched = tessellate(session);
    CHECK(!session.has_retained_meshes(), "the fetch did not use the held mesh");
    CHECK(fetched.out_bin == fresh.out_bin, "a held mesh is not the mesh of a fresh Tessellate");
    const json& a = fetched.result["meshes"][0];
    const json& b = fresh.result["meshes"][0];
    for (const char* field : {"sha256", "totalBytes", "triangleCount", "lod", "bodyId", "bin"}) {
        CHECK(a.value(field, json()) == b.value(field, json()), "handle field %s differs", field);
    }
    CHECK(blob_of(tessellate(session)) == fresh.out_bin, "meshing again after the hit");
}

void test_a_small_mesh_is_not_held() {
    Session session;
    open_with_body(session, BRepPrimAPI_MakeBox(1, 2, 3).Shape());
    const Envelope plan = mesh_only_plan(session, 8, kFineWithEdges);
    CHECK(!plan.out_bin.empty(), "a small mesh rides the reply");
    CHECK(session.accept_prepared(8, 0, kEpoch).ok, "accept");
    CHECK(!session.has_retained_meshes(), "a delivered mesh was held as well");
}

void test_a_failed_artifact_holds_nothing() {
    Session session;
    open_with_body(session, dense_shape());
    json failing = kFineWithEdges;
    failing["__testThrow"] = true;
    CHECK(mesh_only_plan(session, 8, failing).ok.value_or(false), "an artifact is advisory");
    CHECK(session.accept_prepared(8, 0, kEpoch).ok, "accept");
    CHECK(!session.has_retained_meshes(), "a failed artifact left a mesh behind");
}

// ── handed out once, and only for the same request ──────────────────────────

void test_a_held_mesh_is_served_once() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1, 2, 3).Shape();
    Session session;
    open_with_body(session, box, holding_marker(box));
    CHECK(is_marker(tessellate(session)), "the held mesh was not used");
    CHECK(!session.has_retained_meshes(), "released on first use");
    CHECK(!is_marker(tessellate(session)), "served twice");
}

void test_another_tier_leaves_it_waiting() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1, 2, 3).Shape();
    Session session;
    open_with_body(session, box, holding_marker(box));
    CHECK(!is_marker(tessellate(session, "coarse")), "served for another tier");
    CHECK(!is_marker(tessellate(session, "fine", false)), "served without edges");
    CHECK(is_marker(tessellate(session)), "its own request came later");
}

void test_a_bound_id_makes_another_mesh() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1, 2, 3).Shape();
    Session session;
    open_with_body(session, box, holding_marker(box));
    onecad::session::ElementBindingInput binding;
    binding.body_id = kBody;
    binding.topo_key = "f:1";
    binding.element_id = "el_face";
    binding.kind = "face";
    binding.anchor = json::object();
    const auto bound = session.bind_element_ids(session.current_snapshot_id(), {binding});
    CHECK(bound.ok, "bind: %s", bound.error.message.c_str());
    CHECK(!is_marker(tessellate(session)), "the blob carries ids, so a bind outdates it");
    CHECK(!session.has_retained_meshes(), "an outdated mesh can only waste memory");
}

void test_colors_shape_and_state_are_compared() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1, 2, 3).Shape();
    const auto refuses = [&](const char* what, const MeshKey& asked) {
        RetainedMeshes held = holding_marker(box);
        CHECK(!held.take(asked).has_value(), "served although %s", what);
        CHECK(held.empty() && held.bytes() == 0, "still held although %s", what);
    };
    MeshKey colored = key_for(box);
    colored.face_colors = {0xff0000ffu};
    refuses("the face colors differ", colored);
    refuses("the shape differs", key_for(BRepPrimAPI_MakeBox(1, 2, 3).Shape()));

    RetainedMeshes held = holding_marker(box);
    TopTools_IndexedMapOfShape vertices;
    TopExp::MapShapes(box, TopAbs_VERTEX, vertices);
    BRep_Builder().UpdateVertex(TopoDS::Vertex(vertices(1)), 0.5);
    CHECK(!held.take(key_for(box)).has_value(), "served although a tolerance was raised in place");
}

void test_the_byte_cap_holds() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1, 2, 3).Shape();
    RetainedMeshes held(10);
    CHECK(held.keep(key_for(box), marker()), "4 of 10 bytes");
    CHECK(held.keep(key_for(box), marker()), "8 of 10 bytes");
    CHECK(!held.keep(key_for(box), marker()), "12 bytes do not fit into 10");
    CHECK(held.size() == 2 && held.bytes() == 8, "%zu meshes, %zu bytes", held.size(),
          held.bytes());
    CHECK(held.take(key_for(box)).has_value() && held.bytes() == 4, "a hit frees its bytes");
    BodyMesh failed = marker();
    failed.ok = false;
    CHECK(!held.keep(key_for(box), failed), "a failed mesh is never held");
}

// ── nothing outlives its plan ───────────────────────────────────────────────

void test_the_session_lets_go() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(1, 2, 3).Shape();
    const auto after = [&](const char* what, auto&& event) {
        Session session;
        open_with_body(session, box, holding_marker(box));
        CHECK(session.has_retained_meshes(), "nothing to let go of");
        event(session);
        CHECK(!session.has_retained_meshes(), "still held after %s", what);
    };
    after("close", [](Session& s) { s.close(); });
    after("reset", [](Session& s) { s.reset(); });
    after("open", [](Session& s) { s.open("next", 0, kEpoch, "determinism"); });
    after("the next plan", [](Session& s) { mesh_only_plan(s, 9, json()); });
    after("a discarded plan", [](Session& s) {
        mesh_only_plan(s, 9, json());
        s.discard_prepared(9);
    });

    Session session;
    open_with_body(session, dense_shape());
    mesh_only_plan(session, 9, kFineWithEdges);
    session.discard_prepared(9);
    CHECK(!session.has_retained_meshes(), "a discarded plan published its meshes");

    Session closed;
    open_with_body(closed, dense_shape());
    mesh_only_plan(closed, 9, kFineWithEdges);
    closed.close();
    CHECK(closed.accept_prepared(9, 0, kEpoch).ok, "the prepared plan is still there");
    CHECK(!closed.has_retained_meshes(), "a prepared plan kept its meshes past close");
}

// ── one mesher pass ─────────────────────────────────────────────────────────

struct Triangles {
    std::vector<double> nodes;  // xyz and uv, exact
    std::vector<int> indices;

    bool operator==(const Triangles&) const = default;
};

Triangles triangles_of(const TopoDS_Shape& shape) {
    Triangles out;
    TopTools_IndexedMapOfShape faces;
    TopExp::MapShapes(shape, TopAbs_FACE, faces);
    for (int i = 1; i <= faces.Extent(); ++i) {
        TopLoc_Location location;
        const auto mesh = BRep_Tool::Triangulation(TopoDS::Face(faces(i)), location);
        if (mesh.IsNull()) continue;
        for (int n = 1; n <= mesh->NbNodes(); ++n) {
            const gp_Pnt p = mesh->Node(n);
            out.nodes.insert(out.nodes.end(), {p.X(), p.Y(), p.Z()});
            if (mesh->HasUVNodes()) {
                out.nodes.push_back(mesh->UVNode(n).X());
                out.nodes.push_back(mesh->UVNode(n).Y());
            }
        }
        for (int t = 1; t <= mesh->NbTriangles(); ++t) {
            int a = 0, b = 0, c = 0;
            mesh->Triangle(t).Get(a, b, c);
            out.indices.insert(out.indices.end(), {a, b, c});
        }
    }
    return out;
}

std::vector<std::pair<const char*, TopoDS_Shape>> mesher_corpus() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(20, 20, 10).Shape();
    BRepFilletAPI_MakeFillet rounded(box);
    TopTools_IndexedMapOfShape edges;
    TopExp::MapShapes(box, TopAbs_EDGE, edges);
    for (int i = 1; i <= edges.Extent(); ++i) rounded.Add(2.0, TopoDS::Edge(edges(i)));
    const TopoDS_Shape drill =
        BRepPrimAPI_MakeCylinder(gp_Ax2(gp_Pnt(10, 10, -1), gp_Dir(0.1, 0, 1)), 3, 20).Shape();
    return {{"box", box},
            {"rounded box", rounded.Shape()},
            {"tilted hole", BRepAlgoAPI_Cut(box, drill).Shape()},
            {"cone with apex", BRepPrimAPI_MakeCone(5, 0, 10).Shape()},
            {"truncated cone", BRepPrimAPI_MakeCone(5, 2, 10).Shape()},
            {"sphere", BRepPrimAPI_MakeSphere(7).Shape()},
            {"torus", BRepPrimAPI_MakeTorus(10, 3).Shape()}};
}

// The constructor that takes a shape already meshes it, so `Perform()` on top was a
// second pass. Dropping it is only right while a repeated pass changes nothing.
void test_a_second_mesher_pass_changes_nothing() {
    for (const auto& [name, shape] : mesher_corpus()) {
        for (const double linear : {0.5, 0.05}) {
            const TopoDS_Shape once = BRepBuilderAPI_Copy(shape, true, false).Shape();
            const TopoDS_Shape twice = BRepBuilderAPI_Copy(shape, true, false).Shape();
            BRepMesh_IncrementalMesh single;
            single.SetShape(once);
            single.ChangeParameters().Deflection = linear;
            single.ChangeParameters().Angle = 0.0873;
            single.Perform();
            BRepMesh_IncrementalMesh repeated(twice, linear, false, 0.0873, false);
            repeated.Perform();
            const Triangles a = triangles_of(once);
            CHECK(!a.indices.empty(), "%s: no triangles", name);
            CHECK(a == triangles_of(twice), "%s at %g: one pass is not two", name, linear);
        }
    }
}

// A valid body whose hole all but touches its rim, fused onto a ball. At the coarse
// tier the first pass reports a self-intersecting wire and leaves a face bare; the
// repeat, over the edges its neighbours already have, closes it.
TopoDS_Shape body_with_a_hair_thin_wall() {
    const double outer = 4.9, inner = 0.88 * outer, wall = 0.00018;
    const gp_Ax2 rim(gp_Pnt(3.776, 4.367, -4.895), gp_Dir(-9, 6, -8));
    const gp_Ax2 hole(
        rim.Location().Translated(gp_Vec(rim.XDirection()) * (outer - inner - wall)),
        rim.Direction());
    const auto circle = [](const gp_Ax2& axes, double radius) {
        return BRepBuilderAPI_MakeWire(BRepBuilderAPI_MakeEdge(gp_Circ(axes, radius))).Wire();
    };
    BRepBuilderAPI_MakeFace profile(gp_Pln(gp_Ax3(rim)), circle(rim, outer));
    profile.Add(TopoDS::Wire(circle(hole, inner).Reversed()));
    const TopoDS_Shape ring =
        BRepPrimAPI_MakePrism(profile.Face(), gp_Vec(rim.Direction()) * 3.0).Shape();
    const TopoDS_Shape ball = BRepPrimAPI_MakeSphere(gp_Pnt(-7.353, 3.647, 5.8), 11.5).Shape();
    return BRepAlgoAPI_Fuse(ball, ring).Shape();
}

void test_a_face_the_first_pass_leaves_bare_is_meshed() {
    const TopoDS_Shape shape = body_with_a_hair_thin_wall();
    const TopoDS_Shape reference = BRepBuilderAPI_Copy(shape, true, false).Shape();
    Bnd_Box box;
    BRepBndLib::Add(reference, box, false);
    const double diagonal = box.CornerMin().Distance(box.CornerMax());
    BRepMesh_IncrementalMesh repeated(reference, diagonal * 0.01, false, 0.5, false);
    repeated.Perform();
    const std::size_t triangles = triangles_of(reference).indices.size() / 3;

    const auto raw = onecad::tess::tessellate_raw(shape, "coarse");
    CHECK(raw.ok && raw.triangle_count == triangles, "export: ok %d, %u of %zu triangles",
          raw.ok, raw.triangle_count, triangles);
    const BodyMesh mesh =
        onecad::tess::tessellate_body(shape, kBody, "coarse", true, nullptr, nullptr);
    CHECK(mesh.ok && mesh.triangle_count == triangles, "body: ok %d, %u of %zu triangles",
          mesh.ok, mesh.triangle_count, triangles);
}

}  // namespace

int main() {
    test_an_omitted_mesh_answers_the_next_fetch();
    test_a_small_mesh_is_not_held();
    test_a_failed_artifact_holds_nothing();
    test_a_held_mesh_is_served_once();
    test_another_tier_leaves_it_waiting();
    test_a_bound_id_makes_another_mesh();
    test_colors_shape_and_state_are_compared();
    test_the_byte_cap_holds();
    test_the_session_lets_go();
    test_a_second_mesher_pass_changes_nothing();
    test_a_face_the_first_pass_leaves_bare_is_meshed();
    if (g_failures == 0) std::fprintf(stderr, "test_retained_meshes: all checks passed\n");
    return g_failures;
}
