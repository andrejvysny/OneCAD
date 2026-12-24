// PrivateShapes.cpp — see PrivateShapes.h.
#include "session/PrivateShapes.h"

#include <optional>
#include <string>

#include <BRep_CurveRepresentation.hxx>
#include <BRep_PointOnCurve.hxx>
#include <BRep_PointOnCurveOnSurface.hxx>
#include <BRep_PointOnSurface.hxx>
#include <BRep_PointRepresentation.hxx>
#include <BRep_TEdge.hxx>
#include <BRep_TFace.hxx>
#include <BRep_TVertex.hxx>
#include <Geom2d_Curve.hxx>
#include <Geom_Curve.hxx>
#include <Geom_Surface.hxx>
#include <Poly_Triangulation.hxx>
#include <TopoDS_Builder.hxx>
#include <TopoDS_Iterator.hxx>

#include "session/BodyMetrics.h"

namespace onecad::session {

namespace {

// BRep_PointRepresentation has no Copy() of its own; these are all its kinds.
occ::handle<BRep_PointRepresentation> copy_point(const BRep_PointRepresentation& point) {
    if (point.IsPointOnCurve())
        return new BRep_PointOnCurve(point.Parameter(), point.Curve(), point.Location());
    if (point.IsPointOnCurveOnSurface())
        return new BRep_PointOnCurveOnSurface(point.Parameter(), point.PCurve(), point.Surface(),
                                              point.Location());
    return new BRep_PointOnSurface(point.Parameter(), point.Parameter2(), point.Surface(),
                                   point.Location());
}

// EmptyCopy() leaves out what the three calls below add.
void copy_content(const BRep_TVertex& from, BRep_TVertex& to) {
    for (const occ::handle<BRep_PointRepresentation>& point : from.Points())
        to.ChangePoints().Append(copy_point(*point));
}

void copy_content(const BRep_TEdge& from, BRep_TEdge& to) {
    to.ChangeCurves().Clear();
    for (const occ::handle<BRep_CurveRepresentation>& curve : from.Curves())
        to.ChangeCurves().Append(curve->Copy());
}

void copy_content(const BRep_TFace& from, BRep_TFace& to) {
    to.NaturalRestriction(from.NaturalRestriction());
    if (from.NbTriangulations() > 0)
        to.Triangulations(from.Triangulations(), from.ActiveTriangulation());
}

void copy_flags(const TopoDS_TShape& from, TopoDS_TShape& to) {
    to.Free(from.Free());
    to.Modified(from.Modified());  // clears Checked, so before it
    to.Checked(from.Checked());
    to.Orientable(from.Orientable());
    to.Closed(from.Closed());
    to.Infinite(from.Infinite());
    to.Convex(from.Convex());
    to.Locked(from.Locked());
}

}  // namespace

TopoDS_Shape ShapeCloner::operator()(const TopoDS_Shape& source) {
    if (source.IsNull()) return source;
    TopoDS_Shape copy = source;
    copy.TShape(node(source));
    return copy;
}

occ::handle<TopoDS_TShape> ShapeCloner::node(const TopoDS_Shape& source) {
    const TopoDS_TShape& from = *source.TShape();
    if (const auto known = nodes_.find(&from); known != nodes_.end()) return known->second;

    const occ::handle<TopoDS_TShape> to = from.EmptyCopy();
    if (from.ShapeType() == TopAbs_VERTEX)
        copy_content(static_cast<const BRep_TVertex&>(from), static_cast<BRep_TVertex&>(*to));
    else if (from.ShapeType() == TopAbs_EDGE)
        copy_content(static_cast<const BRep_TEdge&>(from), static_cast<BRep_TEdge&>(*to));
    else if (from.ShapeType() == TopAbs_FACE)
        copy_content(static_cast<const BRep_TFace&>(from), static_cast<BRep_TFace&>(*to));

    TopoDS_Shape parent;
    parent.TShape(to);
    for (TopoDS_Iterator it(source, false, false); it.More(); it.Next()) {
        const TopoDS_Shape child = (*this)(it.Value());
        TopoDS_Builder().Add(parent, child);
        child.TShape()->Free(it.Value().TShape()->Free());  // Add freezes it
    }
    copy_flags(from, *to);
    nodes_.emplace(&from, to);
    return to;
}

CheckpointState with_private_shapes(const CheckpointState& state) {
    CheckpointState own = state;
    if (own.source_faces.empty()) {
        for (const SourceLedgerRow& row : state.topology_owners.source_ledger().rows())
            own.source_faces.push_back(row.live_face);
    }
    ShapeCloner clone;
    for (TopoDS_Shape& face : own.source_faces) face = clone(face);
    own.topology_owners.remap_shapes(clone);
    own.partition.remap_shapes(clone);
    for (const std::string& id : own.bodies.ids()) {
        BodyRecord& body = *own.bodies.get_mut(id);
        const BodyRecord source = body;
        body.geom = clone(source.geom);
        carry_metrics(source, body);
    }
    return own;
}

bool bind_source_faces(CheckpointState& state) {
    auto face = state.source_faces.begin();
    return state.topology_owners.source_ledger().remap(
        [&face](const SourceLedgerRow&) { return std::optional<TopoDS_Shape>(*face++); });
}

}  // namespace onecad::session
