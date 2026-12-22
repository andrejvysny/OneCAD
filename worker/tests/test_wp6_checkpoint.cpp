// test_wp6_checkpoint.cpp — M5a checkpoints (SaveCheckpoint / RestoreCheckpoint,
// SCHEMA §7.7). Build + publish a box at step 1, SaveCheckpoint(1) → artifacts +
// signatures + BinTools blobs in the resp tail. Then MUTATE the head (a second regen
// producing a different body) and RestoreCheckpoint(1).
//
// Since kernel-hardening WP-H the restore installs the checkpoint into the
// RESTORED-BASE SLOT and the head is left ALONE — that is the point of the slot
// (§7.7): an unfenced reader between the restore and the plan that names it in
// `baseCheckpoint` must still see the head. So what this file asserts of the
// restore is `restored:true`, no drift, an UNCHANGED head, and `hasRestoredBase`;
// the base's contents and the plan that consumes them are test_restored_base.cpp.
// An absent step ⇒ restored:false (Rust would replay from 0).
// No framework: exit code == failure count.
#include <cstdint>
#include <cstdio>
#include <string>
#include <vector>

#include "io/Checkpoint.h"
#include "nlohmann/json.hpp"
#include "protocol/Dispatcher.h"
#include "protocol/Envelope.h"
#include "session/PlanExecutor.h"
#include "session/Session.h"
#include "session/Signatures.h"
#include "util/Cancel.h"

using nlohmann::json;
using onecad::CancelToken;
using onecad::protocol::Envelope;
using onecad::protocol::HandlerContext;
using onecad::session::Session;

namespace {
int g_failures = 0;
void check(bool cond, const std::string& msg) {
    if (!cond) { std::fprintf(stderr, "FAIL: %s\n", msg.c_str()); ++g_failures; }
}
constexpr const char* kEmpty =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

json rect(double x1, double y1) {
    return json::array({{{"id", "e1"}, {"type", "Line"}, {"p0", {0, 0}}, {"p1", {x1, 0}}},
                        {{"id", "e2"}, {"type", "Line"}, {"p0", {x1, 0}}, {"p1", {x1, y1}}},
                        {{"id", "e3"}, {"type", "Line"}, {"p0", {x1, y1}}, {"p1", {0, y1}}},
                        {{"id", "e4"}, {"type", "Line"}, {"p0", {0, y1}}, {"p1", {0, 0}}}});
}

// Extrude a box of the given size into a fresh from-0 head. Returns the head's
// geometry signature.
std::string build_box(Session& s, double w, double h, double dist) {
    json ops = json::array(
        {json{{"opType", "Sketch"}, {"opId", "op0"}, {"stepIndex", 0},
              {"params", {{"sketchId", "sk"}, {"plane", {{"kind", "XY"}}}, {"entities", rect(w, h)},
                          {"constraints", json::array()}}}},
         json{{"opType", "Extrude"}, {"opId", "op1"}, {"stepIndex", 1},
              {"params", {{"sketchId", "sk"}, {"distance", dist}, {"extrudeMode", "Blind"}, {"booleanMode", "NewBody"}}}}});
    CancelToken tok;
    HandlerContext ctx{tok, [](int) {}, [](Envelope&) {}};
    json args = {{"jobId", 1}, {"documentRevision", 0}, {"workerEpoch", 3},
                 {"expectedBaseHash", kEmpty}, {"prefixHashes", json::array({"a", "b"})},
                 {"targetStep", 1}, {"ops", ops}};
    onecad::session::handle_execute_plan(s, Envelope::request(1, "ExecutePlan", args), ctx);
    onecad::session::handle_accept_prepared(
        s, Envelope::request(1, "AcceptPrepared",
                             json{{"jobId", 1}, {"documentRevision", 0}, {"workerEpoch", 3}}));
    return onecad::session::geometry_signature(s.bodies_copy());
}
Envelope save_step(Session& s, std::uint64_t step, const json& retain = json()) {
    json args = {{"stepIndex", step}};
    if (!retain.is_null()) args["retainSteps"] = retain;
    return onecad::io::handle_save_checkpoint(s, Envelope::request(20, "SaveCheckpoint", args));
}

json restore_step(Session& s, std::uint64_t step, const std::string& expected_hash) {
    return onecad::io::handle_restore_checkpoint(
               s, Envelope::request(21, "RestoreCheckpoint",
                                    json{{"stepIndex", step}, {"checkpointId", "ckpt_probe"},
                                         {"expectedHistoryPrefixHash", expected_hash},
                                         {"workerEpoch", 3}}))
        .result;
}

// The steps the worker still holds. A hash no head ever had makes a held step answer
// drift and an absent one answer neither, so the probe never parks a base.
std::vector<std::uint64_t> held_steps(Session& s, std::uint64_t limit) {
    std::vector<std::uint64_t> held;
    for (std::uint64_t step = 0; step < limit; ++step) {
        if (restore_step(s, step, "no-such-hash").value("driftDetected", false)) held.push_back(step);
    }
    return held;
}

std::string text(const std::vector<std::uint64_t>& steps) { return json(steps).dump(); }

// ONECAD-374: a full head per saved step was kept until the session closed.
void saves_without_a_retain_list_stay_bounded() {
    Session s;
    s.open("doc", 0, 3, "determinism");
    const std::string small = build_box(s, 10, 10, 10);
    save_step(s, 0);
    const std::string big = build_box(s, 20, 20, 20);
    check(restore_step(s, 0, "b").value("restored", false), "retention: step 0 restores");
    for (std::uint64_t step = 1; step < 50; ++step) save_step(s, step);
    const auto held = held_steps(s, 60);
    check(held == std::vector<std::uint64_t>{42, 43, 44, 45, 46, 47, 48, 49},
          "retention: 50 saves without a list hold the newest 8, got " + text(held));

    const auto head = s.head();
    const json gone = restore_step(s, 0, "b");
    check(!gone.value("restored", true) && !gone.value("driftDetected", true),
          "retention: an evicted step answers restored:false without drift");
    check(gone.value("snapshotId", std::uint64_t{0}) == head.snapshot_id &&
              s.head().snapshot_id == head.snapshot_id &&
              s.head().history_prefix_hash == head.history_prefix_hash &&
              onecad::session::geometry_signature(s.bodies_copy()) == big,
          "retention: eviction and the failed restore leave the head unchanged");

    // The base was restored BEFORE its step was evicted: it is a copy of its own.
    check(s.has_restored_base(), "retention: eviction leaves the restored base in place");
    CancelToken tok;
    HandlerContext ctx{tok, [](int) {}, [](Envelope&) {}};
    const json plan = {{"jobId", 9}, {"documentRevision", 0}, {"workerEpoch", 3},
                       {"expectedBaseHash", "b"}, {"prefixHashes", json::array()},
                       {"targetStep", 0}, {"ops", json::array()},
                       {"baseCheckpoint", {{"stepIndex", 0}, {"checkpointId", "ckpt_probe"}}}};
    const Envelope prepared =
        onecad::session::handle_execute_plan(s, Envelope::request(9, "ExecutePlan", plan), ctx);
    check(prepared.ok.value_or(false), "retention: a plan over the base of an evicted step prepares");
    onecad::session::handle_accept_prepared(
        s, Envelope::request(9, "AcceptPrepared",
                             json{{"jobId", 9}, {"documentRevision", 0}, {"workerEpoch", 3}}));
    check(onecad::session::geometry_signature(s.bodies_copy()) == small,
          "retention: that plan publishes the geometry of the evicted step");
}

// The list names what Rust still offers: it decides, never the age of a save.
void a_retain_list_erases_exactly_the_other_steps() {
    Session s;
    s.open("doc", 0, 3, "determinism");
    build_box(s, 10, 10, 10);
    for (std::uint64_t step = 0; step < 6; ++step) save_step(s, step);
    save_step(s, 6, json::array({0, 3, 77}));
    check(held_steps(s, 80) == std::vector<std::uint64_t>{0, 3, 6},
          "retention: listed steps and the saved one stay, got " + text(held_steps(s, 80)));
    for (std::uint64_t step = 7; step < 50; ++step) save_step(s, step, json::array({0, 3}));
    check(held_steps(s, 80) == std::vector<std::uint64_t>{0, 3, 49},
          "retention: the oldest listed step is never aged out, got " + text(held_steps(s, 80)));

    // §4: a malformed optional is an absent one, so it may not erase anything itself.
    for (const json& bad : {json("0"), json{{"0", 1}}, json::array({0, -3}), json::array({0, "3"}),
                            json::array({0, 1.5}), json(nullptr)}) {
        json args = {{"stepIndex", 49}, {"retainSteps", bad}};
        onecad::io::handle_save_checkpoint(s, Envelope::request(22, "SaveCheckpoint", args));
        check(held_steps(s, 80) == std::vector<std::uint64_t>{0, 3, 49},
              "retention: malformed retainSteps " + bad.dump() + " erases nothing");
    }

    json all = json::array();
    for (std::uint64_t step = 0; step < 50; ++step) {
        all.push_back(step);
        save_step(s, step, all);
    }
    check(held_steps(s, 80).size() == 8,
          "retention: the cap bounds a list too, got " + text(held_steps(s, 80)));
    save_step(s, 50, json::array());
    check(held_steps(s, 80) == std::vector<std::uint64_t>{50}, "retention: an empty list keeps one");
}
}  // namespace

int main() {
    Session s;
    s.open("doc", 0, 3, "determinism");

    // Publish a 10x10x10 box, then checkpoint it at step 1.
    const std::string box_sig = build_box(s, 10, 10, 10);
    Envelope save = onecad::io::handle_save_checkpoint(
        s, Envelope::request(2, "SaveCheckpoint", json{{"stepIndex", 1}}));
    check(save.ok.value_or(false), "checkpoint: SaveCheckpoint ok");
    check(save.result.contains("artifacts") && save.result["artifacts"].is_array() &&
              save.result["artifacts"].size() == 1,
          "checkpoint: one per-body artifact");
    check(save.result["artifacts"][0].value("codec", "") == "brep-bintools", "checkpoint: brep-bintools codec");
    const auto& axes = save.result["artifacts"][0]["envelope"];
    check(axes.value("solverPolicyVersion", 0) == 4, "checkpoint: actual solver policy 4");
    check(axes.value("occtFingerprint", "") == "0a6a1dce34181289", "checkpoint: fingerprint unchanged");
    for (const char* key : {"artifactSchemaVersion", "descriptorVersion", "resolverVersion",
                            "quantizationVersion", "signatureVersion"}) {
        check(axes.value(key, 0) == 1, std::string("checkpoint: unchanged axis ") + key);
    }
    check(save.result["artifacts"][0].value("size", std::uint64_t{0}) > 0, "checkpoint: artifact blob non-empty");
    check(!save.out_bin.empty(), "checkpoint: BinTools bytes ride in the resp tail");
    const std::string ckpt_sig = save.result["signatures"].value("geometry", "");
    check(ckpt_sig == box_sig, "checkpoint: saved geometry signature == the box's");

    // Mutate the head: a DIFFERENT box (bigger), replacing the head via a from-0 plan.
    Session s2;  // fresh session to compute the "different" box sig for comparison
    s2.open("doc", 0, 3, "determinism");
    const std::string big_sig = build_box(s2, 20, 20, 20);
    check(big_sig != box_sig, "checkpoint: the mutated box has a different signature");
    // Now mutate s's head to the big box (advance the epoch-consistent head).
    build_box(s, 20, 20, 20);  // s head is now the big box (from-0 replace)
    check(onecad::session::geometry_signature(s.bodies_copy()) == big_sig, "checkpoint: head mutated");

    // Restore the step-1 checkpoint: it is parked as a BASE and the head stays put.
    const std::string ckpt_hash = save.result.value("historyPrefixHash", std::string(""));
    const std::uint64_t head_before = s.current_snapshot_id();
    Envelope restore = onecad::io::handle_restore_checkpoint(
        s, Envelope::request(3, "RestoreCheckpoint",
                             json{{"stepIndex", 1}, {"expectedHistoryPrefixHash", ckpt_hash},
                                  {"workerEpoch", 3}}));
    check(restore.ok.value_or(false), "checkpoint: RestoreCheckpoint ok");
    check(restore.result.value("restored", false), "checkpoint: restored true");
    check(!restore.result.value("driftDetected", true), "checkpoint: no drift");
    check(restore.result.value("snapshotId", std::uint64_t{0}) == head_before,
          "checkpoint (WP-H): the result echoes the UNCHANGED head snapshotId");
    check(s.current_snapshot_id() == head_before,
          "checkpoint (WP-H): a restore does not move the head snapshotId");
    check(onecad::session::geometry_signature(s.bodies_copy()) == big_sig,
          "checkpoint (WP-H): the head still serves ITS OWN geometry after a restore");
    check(s.head().has_restored_base,
          "checkpoint (WP-H): the checkpoint is pending in the restored-base slot");

    // Absent step ⇒ restored:false (Rust replays from 0).
    Envelope absent = onecad::io::handle_restore_checkpoint(
        s, Envelope::request(4, "RestoreCheckpoint",
                             json{{"stepIndex", 99}, {"workerEpoch", 3}}));
    check(absent.ok.value_or(false), "checkpoint: absent-step RestoreCheckpoint is ok (not an error)");
    check(!absent.result.value("restored", true), "checkpoint: absent step ⇒ restored:false");

    saves_without_a_retain_list_stay_bounded();
    a_retain_list_erases_exactly_the_other_steps();

    if (g_failures == 0) std::fprintf(stderr, "wp6_checkpoint: OK\n");
    return g_failures;
}
