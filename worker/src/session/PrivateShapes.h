// PrivateShapes.h — a checkpoint whose shapes only the checkpoint refers to.
//
// Copying a `TopoDS_Shape` copies a handle, and OCCT writes into the TShape behind it:
// a blend raises vertex tolerances on the very body it is given, also when it is
// refused (kernel/validation/ShapeState.h). A checkpoint that shares its TShapes with
// the head or with a plan built on it is therefore changed by a preview or by that
// plan, and the next plan starts from a body no replay produces.
#pragma once

#include <unordered_map>

#include <Standard_Handle.hxx>
#include <TopoDS_Shape.hxx>
#include <TopoDS_TShape.hxx>

#include "session/Session.h"

namespace onecad::session {

// Copies shapes TShape by TShape. Shapes that share a TShape share its copy, child
// order, flags, tolerances and locations are kept, and surfaces, curves and meshes
// stay shared: OCCT replaces those objects, it does not edit them. BRepBuilderAPI_Copy
// is not used because it stores pcurves the source does not have.
class ShapeCloner {
public:
    TopoDS_Shape operator()(const TopoDS_Shape& source);

private:
    occ::handle<TopoDS_TShape> node(const TopoDS_Shape& source);

    std::unordered_map<const TopoDS_TShape*, occ::handle<TopoDS_TShape>> nodes_;
};

// `state` on TShapes of its own: bodies, element bindings, topology owners and
// `source_faces` together, so they still refer to each other.
CheckpointState with_private_shapes(const CheckpointState& state);

// Points the source ledger's rows at `source_faces`, for a plan that takes `state`.
// False when the ledger cannot reserve new rows.
bool bind_source_faces(CheckpointState& state);

}  // namespace onecad::session
