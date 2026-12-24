#include "kernel/validation/ShapeMemo.h"

#include <algorithm>
#include <bit>
#include <cstdlib>
#include <iterator>

#include <BRepCheck_Analyzer.hxx>

#include "util/Log.h"

namespace onecad::kernel::validation {

namespace {

thread_local ShapeMemo *active_memo = nullptr;

// Bitwise, so a NaN equals itself and -0.0 differs from 0.0.
bool same_bits(double a, double b) {
  return std::bit_cast<std::uint64_t>(a) == std::bit_cast<std::uint64_t>(b);
}

} // namespace

bool same_fact(bool a, bool b) { return a == b; }

bool same_fact(const ShapeEvidence &a, const ShapeEvidence &b) {
  return same_bits(a.volume, b.volume) && a.to_json() == b.to_json();
}

bool same_fact(const VolumeProperties &a, const VolumeProperties &b) {
  return same_bits(a.volume, b.volume) && same_bits(a.centre.X(), b.centre.X()) &&
         same_bits(a.centre.Y(), b.centre.Y()) && same_bits(a.centre.Z(), b.centre.Z());
}

bool same_fact(const VolumeMeasurement &a, const VolumeMeasurement &b) {
  return a.measured == b.measured && same_bits(a.volume_mm3, b.volume_mm3) &&
         same_bits(a.relative_error, b.relative_error);
}

ShapeMemo::Entry &ShapeMemo::entry_for(const TopoDS_Shape &shape) {
  const auto found = std::find_if(entries_.begin(), entries_.end(), [&](const Entry &entry) {
    return entry.shape.IsEqual(shape);
  });
  if (found != entries_.end() && found->state.holds_for(shape)) {
    entries_.splice(entries_.begin(), entries_, found);
    return entries_.front();
  }
  if (found != entries_.end()) {
    ++work_.outdated;
    entries_.erase(found);
  }
  entries_.push_front(Entry{shape, ShapeState(shape), ++next_serial_, {}});
  if (entries_.size() > kCapacity)
    entries_.pop_back();
  return entries_.front();
}

void ShapeMemo::report_mismatch() {
  ++work_.mismatches;
  WLOG_ERROR("shape memo: a remembered measurement differs from a fresh one");
#ifdef ONECAD_SHAPE_MEMO_VERIFY
  std::abort();
#endif
}

ShapeMemoScope::ShapeMemoScope(ShapeMemo &memo) : previous_(active_memo) { active_memo = &memo; }

ShapeMemoScope::~ShapeMemoScope() { active_memo = previous_; }

ShapeMemo *ShapeMemoScope::active() { return active_memo; }

bool brep_valid(const TopoDS_Shape &shape) {
  return measure_once(shape, kBrepValid, [&] { return BRepCheck_Analyzer(shape).IsValid(); });
}

} // namespace onecad::kernel::validation
