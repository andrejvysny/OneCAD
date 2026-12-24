// ShapeMemo.h — what one plan or preview has already measured about its shapes.
//
// One modeling step audits the same exact shape several times: `checked_boolean`, the
// operation's publication gate, `validate_published_bodies`, and then the next step's
// input gate. Every gate still runs and still decides; only the measurement below it
// is shared.
//
// The rules that keep an answer from the memo equal to a fresh one:
//   * a fact is found by `IsEqual` (TShape + Location + Orientation) while the entry
//     keeps the shape alive, AND only while its `ShapeState` still holds — an
//     operation that raised a tolerance in place makes the next gate measure again;
//   * each fact is what its own entry point returned. Tier A and Tier B evidence, and
//     the default and the error-bounded volume integration, are separate facts and
//     are never derived from each other: under FMA they need not agree to the bit;
//   * a measurement that was cancelled, failed or threw is never stored.
//
// Owned by `session::ScratchJob` and dropped when its plan or preview ends.
#pragma once

#include <cstddef>
#include <cstdint>
#include <list>
#include <optional>
#include <utility>

#include <TopoDS_Shape.hxx>
#include <gp_Pnt.hxx>

#include "kernel/validation/ShapeAudit.h"
#include "kernel/validation/ShapeState.h"

namespace onecad::kernel::validation {

// `BRepGProp::VolumeProperties(shape, props)` — the default integration.
struct VolumeProperties {
  double volume = 0.0;
  gp_Pnt centre;
};

// One measured volume plus the relative error the measurement ACHIEVED — what
// `BRepGProp::VolumeProperties(shape, props, Eps)` returns (UX-2026-09-14 WP-1,
// decision A-3 / `docs/design/astra/sketch-host-face-transport.md` §3e). Taken by
// `ops::measure_volume`.
struct VolumeMeasurement {
  double volume_mm3 = 0.0;
  double relative_error = 0.0; // achieved, dimensionless; negative ⇒ not measured
  bool measured = false;       // false ⇒ non-finite or the measurement threw
};

struct ShapeFacts {
  std::optional<bool> brep_valid;
  std::optional<ShapeEvidence> base_evidence;   // what every tier collects
  std::optional<ShapeEvidence> tier_b_evidence; // base + manifold + self-interference
  std::optional<VolumeProperties> volume;
  std::optional<VolumeMeasurement> bounded_volume; // at ops::kVolumeEps
};

// How often each fact was really measured. Tests assert on these.
struct ShapeWork {
  std::size_t brep_checks = 0;
  std::size_t base_evidence = 0;
  std::size_t tier_b_evidence = 0;
  std::size_t volumes = 0;
  std::size_t bounded_volumes = 0;
  std::size_t body_metrics = 0; // counted by session::body_metrics
  std::size_t reused = 0;       // answers served from the memo
  std::size_t outdated = 0;     // entries dropped because the shape was changed in place
  std::size_t mismatches = 0;   // verify mode only: a reused fact a fresh one contradicts
};

// Which slot of ShapeFacts a measurement fills and which counter it bumps.
template <class T> struct Fact {
  std::optional<T> ShapeFacts::*slot;
  std::size_t ShapeWork::*runs;
};
inline constexpr Fact<bool> kBrepValid{&ShapeFacts::brep_valid, &ShapeWork::brep_checks};
inline constexpr Fact<ShapeEvidence> kBaseEvidence{&ShapeFacts::base_evidence,
                                                   &ShapeWork::base_evidence};
inline constexpr Fact<ShapeEvidence> kTierBEvidence{&ShapeFacts::tier_b_evidence,
                                                    &ShapeWork::tier_b_evidence};
inline constexpr Fact<VolumeProperties> kVolume{&ShapeFacts::volume, &ShapeWork::volumes};
inline constexpr Fact<VolumeMeasurement> kBoundedVolume{&ShapeFacts::bounded_volume,
                                                        &ShapeWork::bounded_volumes};

bool same_fact(bool a, bool b);
bool same_fact(const ShapeEvidence &a, const ShapeEvidence &b); // all but the timing
bool same_fact(const VolumeProperties &a, const VolumeProperties &b);
bool same_fact(const VolumeMeasurement &a, const VolumeMeasurement &b);

class ShapeMemo {
public:
  // Repeats are close together (a result is the next step's input), so a few recent
  // shapes give the hits; the bound is what keeps superseded bodies from piling up.
  static constexpr std::size_t kCapacity = 16;

  // Answer `fact` for `shape`, calling `measure` only when it is not known. `keep`
  // says whether a fresh result is complete enough to be stored.
  template <class T, class Measure, class Keep>
  T answer(const TopoDS_Shape &shape, const Fact<T> &fact, Measure &&measure, Keep &&keep) {
    const Entry &known = entry_for(shape);
    const std::uint64_t serial = known.serial;
    if (const std::optional<T> &value = known.facts.*fact.slot) {
      ++work_.reused;
      return verify_ ? verified(*value, measure, keep) : *value;
    }
    ++(work_.*fact.runs);
    T fresh = measure();
    if (!keep(fresh))
      return fresh;
    // `measure` nests other facts of this shape, so look the entry up again. A new
    // serial means the shape changed meanwhile and `fresh` describes neither state.
    Entry &entry = entry_for(shape);
    if (entry.serial == serial)
      entry.facts.*fact.slot = fresh;
    return fresh;
  }

  void clear() { entries_.clear(); }
  std::size_t size() const { return entries_.size(); }

  // Verify mode measures again on every reuse, compares, and answers with the fresh
  // value. The ONECAD_SHAPE_MEMO_VERIFY build turns it on everywhere and aborts on a
  // mismatch, so whole suites can be run as the proof.
  void set_verify(bool on) { verify_ = on; }
  bool verifying() const { return verify_; }
  void report_mismatch();

  const ShapeWork &work() const { return work_; }
  void count_body_metrics() { ++work_.body_metrics; }

private:
  struct Entry {
    TopoDS_Shape shape;
    ShapeState state;
    std::uint64_t serial = 0;
    ShapeFacts facts;
  };

  // The current entry of `shape`, moved to the front; new when it was unknown or
  // changed in place.
  Entry &entry_for(const TopoDS_Shape &shape);

  template <class T, class Measure, class Keep>
  T verified(T remembered, Measure &&measure, Keep &&keep) {
    T fresh = measure();
    if (keep(fresh) && !same_fact(remembered, fresh))
      report_mismatch();
    return fresh;
  }

  std::list<Entry> entries_; // most recently used first
  std::uint64_t next_serial_ = 0;
  ShapeWork work_;
#ifdef ONECAD_SHAPE_MEMO_VERIFY
  bool verify_ = true;
#else
  bool verify_ = false;
#endif
};

// Makes `memo` the one `measure_once` uses on THIS THREAD until the scope ends.
//
// The gates are called from every operation with only a shape and a policy, so the
// memo reaches them this way instead of through each signature. The pointer owns
// nothing and is per thread: in-process workers each run plans on their own kernel
// thread, and outside a scope every caller measures for itself.
class ShapeMemoScope {
public:
  explicit ShapeMemoScope(ShapeMemo &memo);
  ~ShapeMemoScope();
  ShapeMemoScope(const ShapeMemoScope &) = delete;
  ShapeMemoScope &operator=(const ShapeMemoScope &) = delete;

  static ShapeMemo *active();

private:
  ShapeMemo *previous_;
};

template <class T, class Measure, class Keep>
T measure_once(const TopoDS_Shape &shape, const Fact<T> &fact, Measure &&measure, Keep &&keep) {
  ShapeMemo *memo = ShapeMemoScope::active();
  if (memo == nullptr || shape.IsNull())
    return measure();
  return memo->answer(shape, fact, std::forward<Measure>(measure), std::forward<Keep>(keep));
}

template <class T, class Measure>
T measure_once(const TopoDS_Shape &shape, const Fact<T> &fact, Measure &&measure) {
  return measure_once(shape, fact, std::forward<Measure>(measure), [](const T &) { return true; });
}

// `BRepCheck_Analyzer(shape).IsValid()`.
bool brep_valid(const TopoDS_Shape &shape);

} // namespace onecad::kernel::validation
