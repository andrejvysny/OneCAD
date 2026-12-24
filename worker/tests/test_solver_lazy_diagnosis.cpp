// A point drag must not pay for diagnoses nobody reads.
//
// Every drag step used to end with a diagnosis of the retained pose, and every
// diagnosis identified the free parameters on a thread of its own. The next step
// threw both away. They are now computed by their first reader, which is only
// safe while two things hold, and each has its cases below:
//   * COST. Drag steps add no retained-pose diagnosis and no free-parameter pass.
//   * EQUALITY. Whoever reads later sees exactly what the eager order produced:
//     the diagnosis of the pose the drag left, whatever changed since.
#include <GCS.h>

#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <functional>
#include <map>
#include <set>
#include <string>
#include <utility>
#include <vector>

#include "nlohmann/json.hpp"
#include "sketch/Sketch.h"
#include "sketch/SketchPoint.h"
#include "sketch/WireSketch.h"
#include "sketch/constraints/Constraints.h"
#include "sketch/solver/ConstraintSolver.h"
#include "sketch/solver/SolverAdapter.h"

using nlohmann::json;
namespace sk = onecad::core::sketch;

namespace {
int g_failures = 0;

void check(bool condition, const std::string& message) {
    if (!condition) {
        std::fprintf(stderr, "FAIL: %s\n", message.c_str());
        ++g_failures;
    }
}

// --- wire sketches ----------------------------------------------------------

struct Wire {
    json entities = json::array();
    json constraints = json::array();
    std::string dragged;
    // Where a caller puts one point behind the solver's back after the drag.
    std::string moved;
    sk::Vec2d moved_to{400, 500};
    // A drive solved from there reads the uninitialised step of PlaneGCS's
    // two-subsystem solve, so not even two eager solvers agree on the outcome.
    bool moved_is_singular = false;

    void point(const std::string& id, double x, double y) {
        entities.push_back({{"id", id}, {"type", "Point"}, {"at", {x, y}}});
    }
    void line(const std::string& id, const std::string& a, const std::string& b) {
        entities.push_back({{"id", id}, {"type", "Line"}, {"p0Ref", a}, {"p1Ref", b}});
    }
    void constrain(const char* type, std::vector<std::string> on) {
        constraints.push_back({{"id", "k" + std::to_string(constraints.size())},
                               {"type", type}, {"entities", std::move(on)}});
    }
    void constrain(const char* type, std::vector<std::string> on, double value) {
        constrain(type, std::move(on));
        constraints.back()["value"] = value;
    }
};

// Dimensioned staircase: one long component, two degrees of freedom.
Wire chain(int links) {
    Wire w;
    double x = 0, y = 0;
    for (int i = 0; i < links; ++i) {
        const std::string n = std::to_string(i);
        const bool across = i % 2 == 0;
        w.point("s" + n, x, y);
        (across ? x : y) += 10;
        w.point("e" + n, x, y);
        w.line("L" + n, "s" + n, "e" + n);
        w.constrain("Distance", {"L" + n}, 10);
        w.constrain(across ? "Horizontal" : "Vertical", {"L" + n});
        if (i > 0) w.constrain("Coincident", {"e" + std::to_string(i - 1), "s" + n});
    }
    w.dragged = "s0";
    w.moved = "e1";
    return w;
}

// Independent welded rectangles: many components, only one of them dragged.
Wire rectangles(int count) {
    Wire w;
    const double corner[4][2] = {{0, 0}, {20, 0}, {20, 15}, {0, 15}};
    for (int r = 0; r < count; ++r) {
        const auto id = [r](const char* kind, int i) {
            return "r" + std::to_string(r) + kind + std::to_string(i);
        };
        for (int i = 0; i < 4; ++i) {
            const int j = (i + 1) % 4;
            w.point(id("a", i), corner[i][0] + 30 * r, corner[i][1]);
            w.point(id("b", i), corner[j][0] + 30 * r, corner[j][1]);
            w.line(id("l", i), id("a", i), id("b", i));
            w.constrain(i % 2 == 0 ? "Horizontal" : "Vertical", {id("l", i)});
        }
        for (int i = 0; i < 4; ++i) w.constrain("Coincident", {id("b", i), id("a", (i + 1) % 4)});
    }
    w.dragged = "r0a0";
    w.moved = "r0a2";
    return w;
}

// One duplicated direction per rectangle: benign redundancy.
Wire redundant_rectangles(int count) {
    Wire w = rectangles(count);
    for (int r = 0; r < count; ++r) {
        const std::string p = "r" + std::to_string(r);
        w.constrain("Parallel", {p + "l0", p + "l2"});
    }
    return w;
}

// Two lengths for one line, away from the dragged component.
Wire conflicting_rectangles(int count) {
    Wire w = rectangles(count);
    const std::string line = "r" + std::to_string(count - 1) + "l0";
    w.constrain("Distance", {line}, 20);
    w.constrain("Distance", {line}, 33);
    return w;
}

// B hangs under a held A, on the same vertical at a fixed distance. Moved
// sideways, both constraints pull along X: B looks half free and in conflict.
Wire hanging() {
    Wire w;
    w.point("a", 5, 0);
    w.point("b", 5, 7);
    w.line("l", "a", "b");
    w.constrain("Fixed", {"a"});
    w.constrain("Vertical", {"l"});
    w.constrain("Distance", {"l"}, 7);
    w.dragged = w.moved = "b";
    w.moved_to = {12, 0};
    w.moved_is_singular = true;
    return w;
}

// The same with its length given twice. Drives that pull B away would turn that
// redundancy into a conflict, were they present when it is diagnosed.
Wire hanging_twice() {
    Wire w = hanging();
    w.constrain("Distance", {"l"}, 7);
    return w;
}

// --- a solver bound to its own sketch, driven as the lane drives it ----------

struct Rig {
    onecad::wire::TranslateResult tr;
    sk::ConstraintSolver solver;
    sk::EntityID dragged;

    explicit Rig(const Wire& wire)
        : tr(onecad::wire::translate({{"sketchId", "lazy"},
                                      {"plane", {{"kind", "XY"}}},
                                      {"entities", wire.entities},
                                      {"constraints", wire.constraints}})) {
        check(tr.ok, "translate: " + tr.error);
        check(sk::SolverAdapter::populateSolver(*tr.sketch, solver), "populate");
        dragged = tr.index.resolve_point(wire.dragged, "");
    }

    sk::SketchPoint& point(const std::string& handle) {
        return *tr.sketch->getEntityAs<sk::SketchPoint>(tr.index.resolve_point(handle, ""));
    }

    // What BeginGesture does: solve, diagnose the result, read the free entities.
    void begin() {
        solver.solve(tr.sketch.get());
        solver.diagnoseRetainedPose(true);
        solver.entitiesWithFreeParams();
    }

    sk::SolverResult drag(int step) {
        const sk::Vec2d target{3 * std::sin(step / 7.0), 3 * std::cos(step / 9.0) - 3};
        return solver.solveWithDrag(dragged, target, tr.sketch.get());
    }

    // Every point coordinate, by wire handle, as raw bits.
    std::map<std::string, std::pair<std::uint64_t, std::uint64_t>> pose() const {
        std::map<std::string, std::pair<std::uint64_t, std::uint64_t>> out;
        const auto bits = [](double value) {
            std::uint64_t raw = 0;
            std::memcpy(&raw, &value, sizeof raw);
            return raw;
        };
        for (const auto& [id, handle] : tr.index.point_to_handle) {
            const auto* p = tr.sketch->getEntityAs<sk::SketchPoint>(id);
            out[handle] = {bits(p->x()), bits(p->y())};
        }
        return out;
    }

    std::vector<std::string> named(const std::vector<sk::ConstraintID>& ids) const {
        std::vector<std::string> out;
        for (const auto& id : ids) out.push_back(tr.index.internal_constraint_to_wire.at(id));
        return out;
    }

    // Every reader of diagnosis state, by wire name.
    json diagnosis() const {
        std::set<std::string> free;
        if (const auto owners = solver.entitiesWithFreeParams()) {
            for (const auto& id : *owners) free.insert(tr.index.handle_for(id));
        } else {
            free.insert("<none>");
        }
        return {{"free", free},
                {"redundant", named(solver.findRedundantConstraints())},
                {"conflicting", named(solver.findConflictingConstraints())},
                {"hasRedundant", solver.hasRedundant()},
                {"hasConflicting", solver.hasConflicting()},
                {"solvable", solver.isSolvable()}};
    }
};

// --- cost -------------------------------------------------------------------

void expect_work(const Rig& rig, std::size_t poses, std::size_t passes, const std::string& when) {
    const auto work = rig.solver.diagnosisWork();
    check(work.retainedPoses == poses && work.freeParamPasses == passes,
          when + ": expected " + std::to_string(poses) + " retained-pose diagnoses and " +
              std::to_string(passes) + " free-parameter passes, got " +
              std::to_string(work.retainedPoses) + " and " +
              std::to_string(work.freeParamPasses));
}

void drag_steps_add_no_unread_diagnosis(const std::string& name, const Wire& wire) {
    Rig rig(wire);
    rig.begin();
    // The solve's own diagnosis is replaced unread, so only one pass is due.
    expect_work(rig, 1, 1, name + "/begin");

    for (int step = 1; step <= 50; ++step) rig.drag(step);
    expect_work(rig, 1, 1, name + "/50 drag steps");

    // The exact solve reuses the dragged pose's diagnosis, so that one is due now.
    // Neither it nor the final one is asked for free parameters.
    rig.solver.solve(rig.tr.sketch.get());
    rig.solver.diagnoseRetainedPose();
    rig.solver.hasRedundant();
    expect_work(rig, 3, 1, name + "/end");

    rig.solver.entitiesWithFreeParams();
    rig.solver.entitiesWithFreeParams();
    expect_work(rig, 3, 2, name + "/first read pays once");
}

void other_drags_add_no_free_parameter_pass() {
    Rig rig(rectangles(2));
    rig.begin();
    sk::ConstraintSolver::DragTargets targets;
    for (int step = 1; step <= 20; ++step) {
        targets.points = {{rig.dragged, {0.1 * step, 0.2 * step}}};
        check(rig.solver.solveWithTargets(targets).success, "targets step");
        check(rig.solver.solveWithGroupDrag(targets.points).success, "group step");
    }
    expect_work(rig, 1, 1, "20 target and 20 group steps");
}

// --- equality with the eager order ------------------------------------------

using Finish = std::function<json(Rig&)>;

// Two solvers over the same sketch take the same steps. One is asked for its
// diagnosis after each, which is the eager order; the other never until the end,
// when a point may have moved already.
void late_reads_match_eager_reads(const std::string& name, const Wire& wire, bool move,
                                  const Finish& finish) {
    Rig eager(wire), lazy(wire);
    eager.begin();
    lazy.begin();
    check(eager.pose() == lazy.pose(), name + ": same begin pose");
    for (int step = 1; step <= 12; ++step) {
        const auto a = eager.drag(step), b = lazy.drag(step);
        eager.diagnosis();
        const std::string at = name + ", step " + std::to_string(step);
        check(a.success == b.success && a.status == b.status, at + ": same outcome");
        check(eager.named(a.conflictingConstraints) == lazy.named(b.conflictingConstraints) &&
                  eager.named(a.redundantConstraints) == lazy.named(b.redundantConstraints),
              at + ": same blamed constraints");
        check(eager.pose() == lazy.pose(), at + ": same pose bits");
    }
    if (move) {
        eager.point(wire.moved).setPosition(wire.moved_to.x, wire.moved_to.y);
        lazy.point(wire.moved).setPosition(wire.moved_to.x, wire.moved_to.y);
    }
    const json expected = finish(eager), got = finish(lazy);
    check(expected == got, name + ": eager " + expected.dump() + " lazy " + got.dump());
    check(eager.pose() == lazy.pose(), name + ": same final pose bits");
}

json solve_outcome(Rig& rig, const sk::SolverResult& result) {
    return {{"success", result.success},
            {"status", static_cast<int>(result.status)},
            {"conflicting", rig.named(result.conflictingConstraints)},
            {"redundant", rig.named(result.redundantConstraints)},
            {"diagnosis", rig.diagnosis()}};
}

json after_group_drag(Rig& rig) {
    return solve_outcome(rig, rig.solver.solveWithGroupDrag({{rig.dragged, {1, 2}}}));
}

json after_targets(Rig& rig) {
    sk::ConstraintSolver::DragTargets targets;
    targets.points = {{rig.dragged, {1, 2}}};
    return solve_outcome(rig, rig.solver.solveWithTargets(targets));
}

void drives_settle_first(const std::string& name, const Wire& wire) {
    const std::vector<std::pair<std::string, Finish>> drives = {
        {"group drag", after_group_drag}, {"targets", after_targets}};
    for (const auto& [drive, finish] : drives) {
        late_reads_match_eager_reads(name + "/" + drive, wire, false, finish);
        if (wire.moved_is_singular) continue;
        late_reads_match_eager_reads(name + "/moved, " + drive, wire, true, finish);
    }
}

void every_reader_settles_first(const std::string& name, const Wire& wire) {
    const std::vector<std::pair<std::string, Finish>> readers = {
        {"read", [](Rig& rig) { return rig.diagnosis(); }},
        {"solve",
         [](Rig& rig) { return solve_outcome(rig, rig.solver.solve(rig.tr.sketch.get())); }},
        // Adds to the free parameters already found and returns to the reference
        // pose, so the pending diagnosis is an input of this one.
        {"diagnose",
         [](Rig& rig) {
             const int dof = rig.solver.diagnose();
             return json{{"dof", dof}, {"diagnosis", rig.diagnosis()}};
         }},
        {"apply",
         [](Rig& rig) {
             rig.solver.applySolution();
             return rig.diagnosis();
         }},
        {"revert",
         [](Rig& rig) {
             rig.solver.revertSolution();
             return rig.diagnosis();
         }},
        {"remove",
         [](Rig& rig) {
             rig.solver.removeConstraint(rig.tr.sketch->getAllConstraints().back()->id());
             const json dropped = rig.diagnosis();
             return json{{"dropped", dropped}, {"dof", rig.solver.diagnose()}};
         }},
    };
    for (const auto& [reader, finish] : readers) {
        late_reads_match_eager_reads(name + "/" + reader, wire, false, finish);
        late_reads_match_eager_reads(name + "/moved, " + reader, wire, true, finish);
    }
    drives_settle_first(name, wire);
}

void a_late_read_describes_the_dragged_pose() {
    const Wire wire = hanging();
    Rig rig(wire);
    rig.begin();
    check(rig.drag(1).success, "moved pose: drag solves");
    rig.point("b").setPosition(wire.moved_to.x, wire.moved_to.y);
    const json seen = rig.diagnosis();
    check(seen["free"].empty() && seen["solvable"] == true && seen["hasRedundant"] == false,
          "moved pose: the dragged pose is fully constrained, got " + seen.dump());
    check(rig.point("b").x() == wire.moved_to.x && rig.point("b").y() == wire.moved_to.y,
          "moved pose: the read moves nothing");

    // Non-vacuity: diagnosed where it stands now, the answer is a different one.
    rig.solver.diagnoseRetainedPose();
    check(!rig.diagnosis()["free"].empty(), "moved pose: the current pose does look free");
}

// --- the vendored half: PlaneGCS --------------------------------------------

struct Lists {
    GCS::VEC_pD parameters;
    std::vector<GCS::VEC_pD> groups;
    bool operator==(const Lists&) const = default;
};

Lists read(const GCS::System& system) {
    Lists out;
    system.getDependentParams(out.parameters);
    system.getDependentParamsGroups(out.groups);
    return out;
}

// Three points on one level, the first held: x2, x3 stay free.
struct Level {
    double v[6] = {0, 0, 5, 0, 9, 0};
    double held[2] = {0, 0};
    GCS::System system;
    GCS::VEC_pD unknowns;

    explicit Level(GCS::QRAlgorithm algorithm) {
        GCS::Point a(&v[0], &v[1]), b(&v[2], &v[3]), c(&v[4], &v[5]);
        system.debugMode = GCS::NoDebug;
        system.qrAlgorithm = algorithm;
        system.addConstraintCoordinateX(a, &held[0], 1, true);
        system.addConstraintCoordinateY(a, &held[1], 1, true);
        system.addConstraintHorizontal(a, b, 2, true);
        system.addConstraintHorizontal(b, c, 3, true);
        for (double& value : v) unknowns.push_back(&value);
        system.declareUnknowns(unknowns);
    }
};

void parameter_lists_do_not_depend_on_when_they_are_built(GCS::QRAlgorithm algorithm) {
    const std::string name = algorithm == GCS::EigenDenseQR ? "dense" : "sparse";
    Level level(algorithm);
    auto& system = level.system;

    system.setDependentParamsAhead(true);
    check(system.diagnose() == 2, name + ": two free coordinates");
    check(system.dependentParamsPasses() == 1, name + ": asked for ahead, runs at once");
    const Lists once = read(system);
    system.diagnose();
    const Lists twice = read(system);
    check(!once.parameters.empty() && twice.parameters.size() > once.parameters.size(),
          name + ": lists accumulate until invalidated");
    system.setDependentParamsAhead(false);

    system.invalidatedDiagnosis();
    system.diagnose();
    check(system.dependentParamsPasses() == 2, name + ": on demand, nothing ran yet");
    level.v[2] = -40;  // the pass works on captured inputs
    check(read(system) == once, name + ": on demand equals ahead");
    level.v[2] = 5;
    system.diagnose();
    check(read(system) == twice, name + ": read in between equals ahead");

    system.invalidatedDiagnosis();
    system.diagnose();
    system.diagnose();
    check(read(system) == twice, name + ": two unread diagnoses equal ahead");

    system.diagnose();
    const auto passes = system.dependentParamsPasses();
    system.invalidatedDiagnosis();
    check(read(system) == Lists{}, name + ": invalidation empties the lists");
    check(system.dependentParamsPasses() == passes, name + ": invalidation drops the unread pass");
}

}  // namespace

int main() {
    drag_steps_add_no_unread_diagnosis("chain", chain(12));
    drag_steps_add_no_unread_diagnosis("rectangles", rectangles(4));
    drag_steps_add_no_unread_diagnosis("redundant", redundant_rectangles(3));
    drag_steps_add_no_unread_diagnosis("conflicting", conflicting_rectangles(3));
    other_drags_add_no_free_parameter_pass();

    every_reader_settles_first("chain", chain(7));
    every_reader_settles_first("rectangles", rectangles(3));
    every_reader_settles_first("redundant", redundant_rectangles(3));
    every_reader_settles_first("conflicting", conflicting_rectangles(3));
    every_reader_settles_first("hanging", hanging());
    every_reader_settles_first("hanging twice", hanging_twice());
    a_late_read_describes_the_dragged_pose();

    parameter_lists_do_not_depend_on_when_they_are_built(GCS::EigenDenseQR);
    parameter_lists_do_not_depend_on_when_they_are_built(GCS::EigenSparseQR);

    if (g_failures == 0) std::printf("test_solver_lazy_diagnosis: all checks passed\n");
    return g_failures == 0 ? 0 : 1;
}
