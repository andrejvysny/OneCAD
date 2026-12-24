#include "kernel/validation/ShapeState.h"

#include <algorithm>
#include <bit>

#include <BRep_CurveOnClosedSurface.hxx>
#include <BRep_CurveOnSurface.hxx>
#include <BRep_CurveRepresentation.hxx>
#include <BRep_GCurve.hxx>
#include <BRep_PointRepresentation.hxx>
#include <BRep_TEdge.hxx>
#include <BRep_TFace.hxx>
#include <BRep_TVertex.hxx>
#include <Geom2d_Curve.hxx>
#include <Geom_Curve.hxx>
#include <Geom_Surface.hxx>
#include <Poly_Polygon2D.hxx>
#include <Poly_Polygon3D.hxx>
#include <Poly_PolygonOnTriangulation.hxx>
#include <Poly_Triangulation.hxx>
#include <TopLoc_Location.hxx>
#include <TopoDS_Iterator.hxx>
#include <TopoDS_TShape.hxx>
#include <gp_Pnt2d.hxx>

namespace onecad::kernel::validation {

namespace {

// Walks a shape without de-duplicating shared sub-shapes: an edge is folded once per
// face it bounds, which costs less than hashing every sub-shape into a map.
class StateWalk {
public:
  // `held` null ⇒ digest only (the comparison path allocates nothing).
  explicit StateWalk(std::vector<occ::handle<Standard_Transient>> *held) : held_(held) {}

  void shape(const TopoDS_Shape &shape) {
    object(shape.TShape());
    location(shape.Location());
    word(static_cast<std::uint64_t>(shape.Orientation()));
    if (shape.IsNull())
      return;
    const TopoDS_TShape &node = *shape.TShape();
    flags(node);
    if (node.ShapeType() == TopAbs_VERTEX)
      vertex(static_cast<const BRep_TVertex &>(node));
    else if (node.ShapeType() == TopAbs_EDGE)
      edge(static_cast<const BRep_TEdge &>(node));
    else if (node.ShapeType() == TopAbs_FACE)
      face(static_cast<const BRep_TFace &>(node));
    word(static_cast<std::uint64_t>(node.NbChildren()));
    for (TopoDS_Iterator it(shape, false, false); it.More(); it.Next())
      this->shape(it.Value());
  }

  std::uint64_t digest() const { return digest_; }

private:
  // splitmix64's finalizer over a running sum: every input bit reaches every output
  // bit, and the order of the words matters.
  void word(std::uint64_t value) {
    std::uint64_t mixed = (digest_ ^ value) + 0x9e3779b97f4a7c15ULL;
    mixed = (mixed ^ (mixed >> 30)) * 0xbf58476d1ce4e5b9ULL;
    mixed = (mixed ^ (mixed >> 27)) * 0x94d049bb133111ebULL;
    digest_ = mixed ^ (mixed >> 31);
  }

  void real(double value) { word(std::bit_cast<std::uint64_t>(value)); }

  void location(const TopLoc_Location &value) {
    word(static_cast<std::uint64_t>(value.HashCode()));
  }

  void object(const occ::handle<Standard_Transient> &value) {
    word(static_cast<std::uint64_t>(reinterpret_cast<std::uintptr_t>(value.get())));
    if (held_ != nullptr && !value.IsNull())
      held_->push_back(value);
  }

  // Free, Modified, Locked and Checked are builder bookkeeping: no measurement reads
  // them, and adding a body to a compound clears Free on a shape that did not change.
  void flags(const TopoDS_TShape &node) {
    word((node.Orientable() ? 1u : 0u) | (node.Closed() ? 2u : 0u) |
         (node.Infinite() ? 4u : 0u) | (node.Convex() ? 8u : 0u));
  }

  void vertex(const BRep_TVertex &node) {
    real(node.Pnt().X());
    real(node.Pnt().Y());
    real(node.Pnt().Z());
    real(node.Tolerance());
    for (const occ::handle<BRep_PointRepresentation> &point : node.Points()) {
      object(point);
      real(point->Parameter());
      if (point->IsPointOnSurface())
        real(point->Parameter2());
      location(point->Location());
    }
  }

  void edge(const BRep_TEdge &node) {
    real(node.Tolerance());
    word((node.SameParameter() ? 1u : 0u) | (node.SameRange() ? 2u : 0u) |
         (node.Degenerated() ? 4u : 0u));
    for (const occ::handle<BRep_CurveRepresentation> &curve : node.Curves())
      representation(curve);
  }

  void representation(const occ::handle<BRep_CurveRepresentation> &curve) {
    object(curve);
    location(curve->Location());
    if (const auto *ranged = dynamic_cast<const BRep_GCurve *>(curve.get())) {
      real(ranged->First());
      real(ranged->Last());
    }
    if (curve->IsCurve3D())
      object(curve->Curve3D());
    if (curve->IsCurveOnSurface())
      object(curve->PCurve());
    if (curve->IsCurveOnClosedSurface())
      object(curve->PCurve2());
    pcurve_ends(*curve);
    if (curve->IsRegularity())
      word(static_cast<std::uint64_t>(curve->Continuity()));
    polygons(*curve);
  }

  // Stored beside the pcurve, and written without touching it or its range.
  void pcurve_ends(const BRep_CurveRepresentation &curve) {
    gp_Pnt2d first, last;
    if (const auto *open = dynamic_cast<const BRep_CurveOnSurface *>(&curve)) {
      open->UVPoints(first, last);
      points(first, last);
    }
    if (const auto *closed = dynamic_cast<const BRep_CurveOnClosedSurface *>(&curve)) {
      closed->UVPoints2(first, last);
      points(first, last);
    }
  }

  void points(const gp_Pnt2d &first, const gp_Pnt2d &last) {
    real(first.X());
    real(first.Y());
    real(last.X());
    real(last.Y());
  }

  void polygons(const BRep_CurveRepresentation &curve) {
    if (curve.IsPolygon3D())
      object(curve.Polygon3D());
    if (curve.IsPolygonOnSurface())
      object(curve.Polygon());
    if (curve.IsPolygonOnTriangulation())
      object(curve.PolygonOnTriangulation());
    if (curve.IsPolygonOnClosedTriangulation())
      object(curve.PolygonOnTriangulation2());
  }

  void face(const BRep_TFace &node) {
    object(node.Surface());
    location(node.Location());
    real(node.Tolerance());
    word(node.NaturalRestriction() ? 1u : 0u);
    object(node.ActiveTriangulation());
  }

  std::uint64_t digest_ = 0;
  std::vector<occ::handle<Standard_Transient>> *held_;
};

} // namespace

ShapeState::ShapeState(const TopoDS_Shape &shape) {
  StateWalk walk(&held_);
  walk.shape(shape);
  digest_ = walk.digest();
  // The walk meets shared sub-shapes several times; hold each object once.
  const auto by_address = [](const auto &a, const auto &b) { return a.get() < b.get(); };
  std::sort(held_.begin(), held_.end(), by_address);
  held_.erase(std::unique(held_.begin(), held_.end()), held_.end());
  held_.shrink_to_fit();
}

bool ShapeState::holds_for(const TopoDS_Shape &shape) const {
  StateWalk walk(nullptr);
  walk.shape(shape);
  return walk.digest() == digest_;
}

} // namespace onecad::kernel::validation
