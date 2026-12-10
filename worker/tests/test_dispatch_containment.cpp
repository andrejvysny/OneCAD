// test_dispatch_containment.cpp — WP15: an exception escaping ANY handler is a
// recoverable OP_FAILED for THAT request (SCHEMA §8, session intact), never a
// dead process. Driven through the Dispatcher's real reader and lane threads
// over a socketpair, because a throw that escapes a lane thread is
// std::terminate — which `dispatch_once` (test_wp5_plan) cannot observe.
//
// Every verb reaches its handler through the single call in
// Dispatcher::execute, so the seams here are a registered throwing handler (per
// lane) and, for a throw from inside a real ExecutePlan step, the
// `plan_op_begin` journal hook the plan executor calls before each op.
//
// Signals are deliberately NOT covered: a SIGSEGV kills the process and the
// Rust supervisor's restart + poison breaker is the containment (SCHEMA §8).
//
// One case per process (argv[1]): a terminate in one case would otherwise hide
// the outcome of the others. No framework: exit code == failure count.
#include <sys/socket.h>
#include <unistd.h>

#include <atomic>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <functional>
#include <stdexcept>
#include <string>
#include <thread>
#include <vector>

#include <Standard_Failure.hxx>

#include "nlohmann/json.hpp"
#include "protocol/Dispatcher.h"
#include "protocol/Envelope.h"
#include "protocol/Frame.h"
#include "session/PlanExecutor.h"
#include "session/Session.h"
#include "session/ShapeMetrics.h"

using nlohmann::json;
using onecad::protocol::Dispatcher;
using onecad::protocol::Envelope;
using onecad::protocol::Frame;
using onecad::protocol::HandlerContext;
using onecad::protocol::JournalHooks;
using onecad::protocol::ReadStatus;
using onecad::session::Session;

namespace {

int g_failures = 0;
void check(bool cond, const std::string& msg) {
    if (!cond) {
        std::fprintf(stderr, "FAIL: %s\n", msg.c_str());
        ++g_failures;
    }
}

constexpr const char* kEmpty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

// Neither std::exception nor Standard_Failure: what a third-party library, a
// `throw` of a plain value, or a foreign runtime could raise.
struct ForeignThrow {
    int code;
};

enum class Kind { Occt, Std, Foreign };

[[noreturn]] void raise(Kind kind) {
    switch (kind) {
        case Kind::Occt: throw Standard_Failure("injected OCCT failure");
        case Kind::Std: throw std::runtime_error("injected std failure");
        case Kind::Foreign: throw ForeignThrow{42};
    }
    throw ForeignThrow{0};
}

const char* name_of(Kind kind) {
    switch (kind) {
        case Kind::Occt: return "Standard_Failure";
        case Kind::Std: return "std::exception";
        case Kind::Foreign: return "non-std exception";
    }
    return "?";
}

Envelope ok_handler(const Envelope& req, const std::vector<std::uint8_t>&, HandlerContext&) {
    return Envelope::ok_response(req.id, json{{"served", true}});
}

// A Dispatcher running on its real lanes over a socketpair; the test is the host.
class Wire {
public:
    explicit Wire(std::function<void(Dispatcher&)> setup) {
        int sv[2];
        check(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0, "socketpair");
        host_ = sv[0];
        worker_in_ = sv[1];
        worker_out_ = dup(sv[1]);
        setup(d_);
        runner_ = std::thread([this] { d_.run(worker_in_, worker_out_, nullptr); });
    }
    ~Wire() {
        ::shutdown(host_, SHUT_WR);  // EOF: the reader ends, the lanes drain and join
        runner_.join();
        d_.close_input();
        ::close(worker_out_);
        ::close(host_);
    }

    void send(std::uint64_t id, const std::string& verb, const json& args = json::object()) {
        Frame f;
        f.json = onecad::protocol::serialize(Envelope::request(id, verb, args));
        check(onecad::protocol::write_frame(host_, f), "write_frame(" + verb + ")");
    }

    // The next frame on the wire, parsed; null when the stream ended.
    json next() {
        onecad::protocol::ReadResult rr = onecad::protocol::read_frame(host_);
        if (rr.status != ReadStatus::Ok) return json();
        return json::parse(rr.frame.json, nullptr, false);
    }

    // The terminal resp for `id`; streamed events (planStep) are skipped.
    json terminal(std::uint64_t id) {
        for (;;) {
            json frame = next();
            if (frame.is_null()) {
                check(false, "no terminal frame for id " + std::to_string(id));
                return frame;
            }
            if (frame.value("t", "") == "resp" && frame.value("id", std::uint64_t{0}) == id) {
                return frame;
            }
        }
    }

private:
    Dispatcher d_;
    int host_ = -1;
    int worker_in_ = -1;
    int worker_out_ = -1;
    std::thread runner_;
};

void expect_op_failed(const json& frame, const std::string& what) {
    check(frame.is_object() && frame.value("ok", true) == false, what + ": terminal is ok:false");
    if (!frame.is_object() || !frame.contains("error")) return;
    check(frame["error"].value("code", "") == "OP_FAILED",
          what + ": error.code OP_FAILED (got " + frame["error"].value("code", "") + ")");
    check(frame["error"].value("retriable", true) == false, what + ": not retriable");
}

void expect_served(const json& frame, const std::string& what) {
    check(frame.is_object() && frame.value("ok", false) &&
              frame["result"].value("served", false),
          what + ": the next request on the lane is served");
}

// Each lane: a throwing handler answers OP_FAILED, then the same lane serves
// the next request — so the lane thread (and the process) survived.
void test_lanes(Kind kind) {
    Wire wire([kind](Dispatcher& d) {
        const auto thrower = [kind](const Envelope&, const std::vector<std::uint8_t>&,
                                    HandlerContext&) -> Envelope { raise(kind); };
        d.register_verb("KernelThrow", thrower);
        d.register_verb("KernelOk", ok_handler);
        d.register_solver_verb("SolverThrow", thrower);
        d.register_solver_verb("SolverOk", ok_handler);
        d.register_status_verb("StatusThrow", thrower);
        d.register_status_verb("StatusOk", ok_handler);
    });
    std::uint64_t id = 1;
    for (const std::string lane : {"Kernel", "Solver", "Status"}) {
        const std::string what = lane + " lane, " + name_of(kind);
        wire.send(id, lane + "Throw");
        expect_op_failed(wire.terminal(id), what);
        ++id;
        wire.send(id, lane + "Ok");
        expect_served(wire.terminal(id), what);
        ++id;
    }
}

// A frame whose text is not valid UTF-8 (an exception message, a STEP name)
// cannot be dumped as JSON. It must take the §3.4 serialization fallback (an
// OP_FAILED terminal, or a Failed substitute for an event) and not escape the
// lane thread.
void test_unserializable_terminal() {
    Wire wire([](Dispatcher& d) {
        d.register_verb("BadMessage", [](const Envelope&, const std::vector<std::uint8_t>&,
                                         HandlerContext&) -> Envelope {
            throw std::runtime_error("kernel said \xff\xfe");
        });
        d.register_verb("BadResult", [](const Envelope& req, const std::vector<std::uint8_t>&,
                                        HandlerContext&) {
            return Envelope::ok_response(req.id, json{{"name", "solid \xff"}});
        });
        // A planStep the encoder rejects is replaced by the §3.4 Failed
        // substitute, and the producer is told so (PlanExecutor then rolls the
        // step back); the request itself still ends normally.
        d.register_verb("BadEvent", [](const Envelope& req, const std::vector<std::uint8_t>&,
                                       HandlerContext& ctx) {
            Envelope step = Envelope::event(req.id, "planStep", 0,
                                            json{{"stepIndex", 0}, {"bodyId", "body_\xff"}});
            ctx.emit(step);
            return Envelope::ok_response(req.id,
                                         json{{"substituted", ctx.last_emit_substituted()}});
        });
        d.register_verb("KernelOk", ok_handler);
    });
    wire.send(1, "BadMessage");
    expect_op_failed(wire.terminal(1), "invalid UTF-8 exception message");
    wire.send(2, "BadResult");
    expect_op_failed(wire.terminal(2), "invalid UTF-8 result");

    wire.send(3, "BadEvent");
    const json event = wire.next();
    check(event.value("t", "") == "event" && event.value("stepIndex", -1) == 0 &&
              event["payload"].value("status", "") == "Failed" &&
              event["payload"]["diagnostics"][0].value("code", "") ==
                  "EVENT_SERIALIZATION_FAILED",
          "invalid UTF-8 planStep: the §3.4 Failed substitute event is sent");
    const json done = wire.terminal(3);
    check(done.value("ok", false) && done["result"].value("substituted", false),
          "invalid UTF-8 planStep: the producer is told the event was substituted");

    wire.send(4, "KernelOk");
    expect_served(wire.terminal(4), "after invalid UTF-8 frames");
}

json rect_sketch(double w, double h) {
    const auto line = [](const char* id, double x0, double y0, double x1, double y1) {
        return json{{"id", id},
                    {"type", "Line"},
                    {"p0", json::array({x0, y0})},
                    {"p1", json::array({x1, y1})}};
    };
    json params = {{"sketchId", "sk1"},
                   {"plane", {{"kind", "XY"}}},
                   {"entities", json::array({line("e1", 0, 0, w, 0), line("e2", w, 0, w, h),
                                             line("e3", w, h, 0, h), line("e4", 0, h, 0, 0)})},
                   {"constraints", json::array()}};
    return json{{"opType", "Sketch"}, {"opId", "op0"}, {"stepIndex", 0}, {"params", params}};
}

json box_plan(std::uint64_t job_id) {
    const json extrude = {{"opType", "Extrude"},
                          {"opId", "op1"},
                          {"stepIndex", 1},
                          {"params",
                           {{"sketchId", "sk1"},
                            {"distance", 20.0},
                            {"extrudeMode", "Blind"},
                            {"booleanMode", "NewBody"}}}};
    return json{{"jobId", job_id},
                {"documentRevision", 0},
                {"workerEpoch", 3},
                {"expectedBaseHash", kEmpty},
                {"prefixHashes", json::array({"h0", "h1"})},
                {"targetStep", 2},
                {"ops", json::array({rect_sketch(10, 10), extrude})}};
}

// A throw from inside a real ExecutePlan step (the Extrude, after the Sketch
// step streamed its planStep): OP_FAILED, no scratch stored, and the next plan
// on the same session prepares and publishes the analytic 10 x 10 x 20 box.
void test_plan_step(Kind kind) {
    Session session;
    session.open("doc", 0, 3, "determinism");
    std::atomic<bool> armed{true};
    Wire wire([&](Dispatcher& d) {
        d.register_verb("ExecutePlan", [&session](const Envelope& r,
                                                  const std::vector<std::uint8_t>&,
                                                  HandlerContext& ctx) {
            return onecad::session::handle_execute_plan(session, r, ctx);
        });
        d.register_verb("AcceptPrepared", [&session](const Envelope& r,
                                                     const std::vector<std::uint8_t>&,
                                                     HandlerContext&) {
            return onecad::session::handle_accept_prepared(session, r);
        });
        JournalHooks hooks;
        hooks.plan_op_begin = [&armed, kind](std::uint64_t, std::uint64_t, std::size_t position,
                                             const std::string&, const std::string&) {
            if (position == 1 && armed.load()) raise(kind);
        };
        d.set_journal_hooks(std::move(hooks));
    });
    const std::string what = std::string("ExecutePlan step, ") + name_of(kind);

    wire.send(1, "ExecutePlan", box_plan(1));
    expect_op_failed(wire.terminal(1), what);
    check(!session.has_scratch(), what + ": no prepared scratch was stored");

    armed.store(false);
    wire.send(2, "ExecutePlan", box_plan(2));
    const json prepared = wire.terminal(2);
    check(prepared.value("ok", false) &&
              prepared["result"].value("stoppedReason", "") == "completed",
          what + ": the next plan prepares");
    wire.send(3, "AcceptPrepared", json{{"jobId", 2}, {"documentRevision", 0}, {"workerEpoch", 3}});
    check(wire.terminal(3).value("ok", false), what + ": the next plan is accepted");

    const onecad::session::BodyStore bodies = session.bodies_copy();
    const onecad::session::BodyRecord* body = bodies.get("body_op1");
    const double volume = body ? onecad::session::shape_volume(body->geom) : -1.0;
    // Analytic 10 x 10 x 20 = 2000 mm^3; 1e-6 relative covers volume integration.
    check(std::abs(volume - 2000.0) <= 2000.0 * 1e-6,
          what + ": published box volume " + std::to_string(volume) + " == 2000");
}

}  // namespace

int main(int argc, char** argv) {
    const std::string which = argc > 1 ? argv[1] : "";
    if (which == "lanes_known") {
        test_lanes(Kind::Occt);
        test_lanes(Kind::Std);
    } else if (which == "lanes_foreign") {
        test_lanes(Kind::Foreign);
    } else if (which == "unserializable") {
        test_unserializable_terminal();
    } else if (which == "plan_step_known") {
        test_plan_step(Kind::Occt);
        test_plan_step(Kind::Std);
    } else if (which == "plan_step_foreign") {
        test_plan_step(Kind::Foreign);
    } else {
        std::fprintf(stderr, "usage: test_dispatch_containment <case>\n");
        return 1;
    }
    if (g_failures == 0) std::fprintf(stderr, "dispatch_containment %s: OK\n", which.c_str());
    return g_failures;
}
