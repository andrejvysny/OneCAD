// BodyMetrics.h — the §12 metrics of a body, measured once per geometry.
//
// `geometry_signature` folds EVERY body after EVERY step. Measuring each body each
// time made a plan of N bodies cost N² measurements; a body that a step did not
// touch cannot have moved, so its metrics are kept on its `BodyRecord`.
#pragma once

#include <TopoDS_Shape.hxx>

#include "kernel/validation/ShapeState.h"
#include "session/BodyStore.h"
#include "session/ShapeMetrics.h"

namespace onecad::session {

// Metrics together with the exact shape, and the state of that shape, they describe.
struct MeasuredBody {
    TopoDS_Shape shape;
    kernel::validation::ShapeState state;
    ShapeMetrics metrics;
};

// `compute_shape_metrics(body.geom)`, or the value it returned earlier when neither
// the record's shape nor anything inside it changed since. Not synchronized: call it
// on records the calling lane owns (scratch, or a copy of the head).
ShapeMetrics body_metrics(const BodyRecord& body);

// Hands the metrics of `from` to `to`, whose `geom` is an exact copy of its shape.
void carry_metrics(const BodyRecord& from, BodyRecord& to);

// Whether every measured body still is what was measured. False after a preview or a
// range probe on the head has written into one of the shapes.
bool unchanged_since_measured(const BodyStore& bodies);

}  // namespace onecad::session
