// test_shared_nodes.cpp — the faces of one body carry equal positions at a shared
// edge, also when they carry different locations (ONECAD-391B). A relocated face
// computes the point through its own transform, so it came out as 1e-16 where the
// other face had 0, and f32 keeps that difference near zero.
// No framework: exit == failures.
#include <array>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <map>
#include <string>
#include <utility>
#include <vector>

#include <BRepAlgoAPI_Cut.hxx>
#include <BRepAlgoAPI_Fuse.hxx>
#include <BRepBuilderAPI_Transform.hxx>
#include <BRepCheck_Analyzer.hxx>
#include <BRepPrimAPI_MakeBox.hxx>
#include <BRepPrimAPI_MakeCone.hxx>
#include <BRepPrimAPI_MakeCylinder.hxx>
#include <TopoDS_Shape.hxx>
#include <gp_Ax1.hxx>
#include <gp_Trsf.hxx>

#include "tess/Tessellate.h"

namespace {

int g_failures = 0;
void check(bool cond, const std::string& msg) {
    if (!cond) {
        std::fprintf(stderr, "FAIL: %s\n", msg.c_str());
        ++g_failures;
    }
}

// Edges not used exactly once in each direction, joining bit-equal positions only.
int unmatched_edges(const std::vector<float>& positions,
                    const std::vector<std::uint32_t>& indices) {
    std::map<std::array<std::uint32_t, 3>, int> vertex_of;
    std::map<std::pair<int, int>, std::array<int, 2>> uses;
    for (std::size_t t = 0; t + 2 < indices.size(); t += 3) {
        std::array<int, 3> corner{};
        for (std::size_t c = 0; c < 3; ++c) {
            std::array<std::uint32_t, 3> key{};
            for (std::size_t axis = 0; axis < 3; ++axis) {
                const float value = positions[3 * indices[t + c] + axis] + 0.0F;  // -0 is 0
                std::memcpy(&key[axis], &value, sizeof value);
            }
            corner[c] = vertex_of.emplace(key, static_cast<int>(vertex_of.size())).first->second;
        }
        if (corner[0] == corner[1] || corner[1] == corner[2] || corner[2] == corner[0]) continue;
        for (std::size_t c = 0; c < 3; ++c) {
            const int a = corner[c], b = corner[(c + 1) % 3];
            ++uses[{std::min(a, b), std::max(a, b)}][a > b ? 1 : 0];
        }
    }
    int unmatched = 0;
    for (const auto& [edge, count] : uses) unmatched += count[0] != 1 || count[1] != 1;
    return unmatched;
}

TopoDS_Shape turned(const TopoDS_Shape& shape, const gp_Dir& axis, double degrees) {
    gp_Trsf turn;
    turn.SetRotation(gp_Ax1(gp_Pnt(0, 0, 0), axis), degrees * M_PI / 180.0);
    // copy=false: the faces keep their geometry and gain a location (TransformBody).
    return BRepBuilderAPI_Transform(shape, turn, false).Shape();
}

void check_closed(const TopoDS_Shape& shape, const std::string& what) {
    check(BRepCheck_Analyzer(shape).IsValid(), what + ": the solid itself is valid");
    const auto raw = onecad::tess::tessellate_raw(shape, "fine");
    check(raw.ok && raw.triangle_count > 0, what + ": tessellated");
    const int unmatched = unmatched_edges(raw.positions, raw.indices);
    check(unmatched == 0, what + ": " + std::to_string(unmatched) + " unmatched edges");
}

}  // namespace

int main() {
    const TopoDS_Shape box = BRepPrimAPI_MakeBox(gp_Pnt(-10, -10, 0), 20, 20, 5).Shape();
    const TopoDS_Shape disc = BRepPrimAPI_MakeCylinder(10, 5).Shape();
    const TopoDS_Shape post = BRepPrimAPI_MakeCylinder(2.4, 13).Shape();
    const TopoDS_Shape cone = BRepPrimAPI_MakeCone(3, 0, 13).Shape();
    for (const double angle : {0.0, 15.0, 30.0, 45.0, 60.0, 90.0, 120.0, 135.0}) {
        const std::string at = " at " + std::to_string(static_cast<int>(angle));
        for (const auto& [name, tool] : {std::pair{"post", post}, std::pair{"cone", cone}}) {
            const TopoDS_Shape moved = turned(tool, gp_Dir(0, 0, 1), angle);
            check_closed(BRepAlgoAPI_Fuse(disc, moved).Shape(), name + (" on disc" + at));
            check_closed(BRepAlgoAPI_Fuse(box, moved).Shape(), name + (" on box" + at));
            check_closed(BRepAlgoAPI_Cut(box, moved).Shape(), name + (" from box" + at));
        }
        const TopoDS_Shape plate = turned(box, gp_Dir(1, 0, 0), angle);
        check_closed(BRepAlgoAPI_Fuse(plate, turned(post, gp_Dir(1, 0, 0), angle)).Shape(),
                     "tilted pair" + at);
    }
    if (g_failures == 0) std::fprintf(stderr, "shared_nodes: OK\n");
    return g_failures;
}
