// ShapeState.h — has a shape been changed in place since it was measured?
//
// `TopoDS_Shape::IsEqual` compares TShape + Location + Orientation, so it cannot see
// a write INTO the TShape, and OCCT does write into its inputs: `ChFi3d_Builder`
// raises vertex tolerances on the very body it blends. Anything remembered about a
// shape is therefore remembered together with its state and dropped when that moved.
#pragma once

#include <cstdint>
#include <vector>

#include <Standard_Handle.hxx>
#include <Standard_Transient.hxx>
#include <TopoDS_Shape.hxx>

namespace onecad::kernel::validation {

// A digest over everything mutable below a shape: child lists, closed/orientable
// flags, vertex points, every tolerance, edge curve lists, ranges and pcurve ends, and
// the surfaces, curves, polygons and triangulations by address.
//
// The referenced geometry objects are held, so no address in the digest can be
// reused while the state lives. Their CONTENTS are not digested: replacing a curve
// is seen, editing the poles of a shared curve is not. OCCT replaces.
class ShapeState {
public:
  ShapeState() = default;
  explicit ShapeState(const TopoDS_Shape &shape);

  // Whether `shape` is exactly as it was when this state was taken.
  bool holds_for(const TopoDS_Shape &shape) const;

private:
  std::uint64_t digest_ = 0;
  std::vector<occ::handle<Standard_Transient>> held_;
};

} // namespace onecad::kernel::validation
