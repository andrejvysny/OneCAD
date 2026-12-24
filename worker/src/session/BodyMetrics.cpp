// BodyMetrics.cpp — see BodyMetrics.h.
#include "session/BodyMetrics.h"

#include <algorithm>
#include <memory>
#include <utility>

#include "kernel/validation/ShapeMemo.h"

namespace onecad::session {

using kernel::validation::ShapeMemo;
using kernel::validation::ShapeMemoScope;
using kernel::validation::ShapeState;

namespace {

bool describes(const MeasuredBody& measured, const TopoDS_Shape& shape) {
    return measured.shape.IsEqual(shape) && measured.state.holds_for(shape);
}

}  // namespace

ShapeMetrics body_metrics(const BodyRecord& body) {
    if (body.geom.IsNull()) return compute_shape_metrics(body.geom);
    ShapeMemo* memo = ShapeMemoScope::active();
    if (body.measured && describes(*body.measured, body.geom)) {
        if (memo != nullptr && memo->verifying() &&
            compute_shape_metrics(body.geom) != body.measured->metrics) {
            memo->report_mismatch();
        }
        return body.measured->metrics;
    }
    if (memo != nullptr) memo->count_body_metrics();
    MeasuredBody fresh{body.geom, ShapeState(body.geom), {}};
    fresh.metrics = compute_shape_metrics(body.geom);
    body.measured = std::make_shared<const MeasuredBody>(std::move(fresh));
    return body.measured->metrics;
}

void carry_metrics(const BodyRecord& from, BodyRecord& to) {
    to.measured.reset();
    if (!from.measured || !describes(*from.measured, from.geom)) return;
    to.measured = std::make_shared<const MeasuredBody>(
        MeasuredBody{to.geom, ShapeState(to.geom), from.measured->metrics});
}

bool unchanged_since_measured(const BodyStore& bodies) {
    return std::all_of(bodies.all().begin(), bodies.all().end(), [](const auto& entry) {
        const BodyRecord& body = entry.second;
        return !body.measured || describes(*body.measured, body.geom);
    });
}

}  // namespace onecad::session
