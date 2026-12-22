#pragma once

#include <algorithm>
#include <cstddef>
#include <optional>
#include <vector>

#include <BRep_Tool.hxx>
#include <Poly_PolygonOnTriangulation.hxx>
#include <Poly_Triangulation.hxx>
#include <Precision.hxx>
#include <TopExp.hxx>
#include <TopExp_Explorer.hxx>
#include <TopLoc_Location.hxx>
#include <TopTools_IndexedMapOfShape.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Edge.hxx>
#include <TopoDS_Face.hxx>
#include <TopoDS_Vertex.hxx>
#include <gp_Pnt.hxx>

namespace onecad::tess {

// One position per mesh node that several faces of a body share.
//
// The mesher discretizes a shared edge once, but each face stores the nodes in its
// own frame. When the faces carry different locations (a relocated body in a later
// Boolean), mapping the copies back rounds differently, and near zero f32 keeps the
// difference. Which nodes are the same point is known from the topology, so the first
// face's copy is used for all: no nearness decides it. Copies that already agree, the
// ordinary case, leave the mesh byte-identical.
class SharedNodes {
public:
    explicit SharedNodes(const TopoDS_Shape& body) {
        TopExp::MapShapes(body, TopAbs_EDGE, edges_);
        TopExp::MapShapes(body, TopAbs_VERTEX, vertices_);
        edge_points_.resize(static_cast<std::size_t>(edges_.Extent()));
        vertex_points_.resize(static_cast<std::size_t>(vertices_.Extent()));
    }

    // `points` are the nodes of `triangulation`, the mesh of `face`, in body space.
    void unify(const TopoDS_Face& face, const Handle(Poly_Triangulation)& triangulation,
               const TopLoc_Location& location, std::vector<gp_Pnt>& points) {
        for (TopExp_Explorer it(face, TopAbs_EDGE); it.More(); it.Next()) {
            const TopoDS_Edge edge = TopoDS::Edge(it.Current());
            const Handle(Poly_PolygonOnTriangulation) polygon =
                BRep_Tool::PolygonOnTriangulation(edge, triangulation, location);
            const int index = edges_.FindIndex(edge);
            if (polygon.IsNull() || index < 1) continue;
            const int count = polygon->NbNodes();
            auto& shared = edge_points_[static_cast<std::size_t>(index - 1)];
            shared.resize(std::max(shared.size(), static_cast<std::size_t>(count)));
            // A degenerated edge is one vertex however many nodes it has.
            const bool pole = BRep_Tool::Degenerated(edge);
            for (int i = 1; i <= count; ++i) {
                gp_Pnt& point = points[static_cast<std::size_t>(polygon->Node(i) - 1)];
                if (pole || i == 1 || i == count) {
                    join_vertex(edge, point);
                } else {
                    join(shared[static_cast<std::size_t>(i - 1)], point);
                }
            }
        }
    }

private:
    // Copies differ by round-off only. A larger gap would mean that two faces do not
    // list the nodes of this edge alike, so the point is left where it is.
    static bool same(const gp_Pnt& a, const gp_Pnt& b) {
        return a.Distance(b) <= Precision::Confusion();
    }

    static void join(std::optional<gp_Pnt>& shared, gp_Pnt& point) {
        if (!shared) {
            shared = point;
        } else if (same(*shared, point)) {
            point = *shared;
        }
    }

    void join_vertex(const TopoDS_Edge& edge, gp_Pnt& point) {
        TopoDS_Vertex ends[2];
        TopExp::Vertices(edge, ends[0], ends[1]);
        int nearest = 0;
        double best = 0.0;
        for (const TopoDS_Vertex& end : ends) {
            if (end.IsNull()) continue;
            const double distance = BRep_Tool::Pnt(end).Distance(point);
            if (nearest == 0 || distance < best) {
                nearest = vertices_.FindIndex(end);
                best = distance;
            }
        }
        if (nearest > 0) join(vertex_points_[static_cast<std::size_t>(nearest - 1)], point);
    }

    TopTools_IndexedMapOfShape edges_;
    TopTools_IndexedMapOfShape vertices_;
    std::vector<std::vector<std::optional<gp_Pnt>>> edge_points_;
    std::vector<std::optional<gp_Pnt>> vertex_points_;
};

}  // namespace onecad::tess
