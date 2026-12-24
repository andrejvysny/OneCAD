// ScratchJob.h — the scratch state one ExecutePlan builds, before publish (W-WP5).
//
// SCHEMA §7.2: the worker executes a plan step-by-step into SCRATCH job state,
// NEVER mutating the active session mid-plan; it stops at the first failure /
// NeedsRepair preparing snapshot `m−1`, and ends with a terminal `PlanPrepared`.
// Rust then publishes (`AcceptPrepared`) or drops (`DiscardPrepared`).
//
// A `ScratchJob` is:
//   * a CLONE of the session `BodyStore` at fence time (real TopoDS_Shape, W-WP5),
//     mutated by each op;
//   * a CLONE of the session `ElementMapPartition` (referenced/minted elements),
//     rebound by each op's OCCT history → per-step elementMapDelta;
//   * the sketch definitions materialized by Sketch ops in THIS plan (raw Sketch op
//     params, so a later Extrude can rebuild its profile without touching the live
//     session);
//   * the prepared opaque `historyPrefixHash` token (echoed on PlanPrepared,
//     adopted as the session head on accept — the worker never computes it;
//     see HistoryHash.h);
//   * the terminal bookkeeping + the cached `PlanPrepared` result json for
//     idempotent re-return of a re-sent jobId.
//
// Exactly one scratch exists at a time (SCHEMA §7.2): `Session` holds an
// `optional<ScratchJob>`; a second ExecutePlan with a DIFFERENT jobId while one is
// prepared is a PROTOCOL_ERROR (Session.cpp / the W-WP4 report).
#pragma once

#include <cstdint>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include <map>

#include "elementmap/ElementMapPartition.h"
#include "kernel/validation/ShapeMemo.h"
#include "nlohmann/json.hpp"
#include "ops/GearOp.h"
#include "session/BodyStore.h"
#include "session/RetainedMeshes.h"
#include "session/TopologyOrigins.h"

namespace onecad::session {

// One entry of the PlanPrepared per-step summary (SCHEMA §7.2 `perStepResults`).
struct StepResult {
    std::uint64_t step_index = 0;
    std::string status;                  // "ok" | "opFailed" | "needsRepair"
    std::vector<std::string> body_ids;   // bodies present/produced at this step
    std::optional<std::uint64_t> ref_count;  // needsRepair: number of unresolved refs
    std::string message;                 // opFailed: the §8 recoverable message (why)
    nlohmann::json diagnostics = nlohmann::json::array();  // optional structured evidence
};

struct ResolvedInputEvidence {
    std::size_t input_index = 0;
    std::string element_id;
    std::string body_id;
    std::string kind;
    nlohmann::json descriptor = nlohmann::json::object();
    nlohmann::json anchor = nlohmann::json::object();
    OriginState origin_state = OriginState::Unknown;
    std::string producer_record_id;
};

struct ResolvedOpEvidence {
    std::string effective_hash;
    std::vector<ResolvedInputEvidence> inputs;
};

using ResolvedInputEvidenceLedger = std::map<std::string, ResolvedOpEvidence>;

struct ScratchJob {
    std::uint64_t job_id = 0;

    // The plan's documentRevision (D4): Rust-owned advisory edit counter carried in
    // the ExecutePlan args. The worker NEVER fences on it (only workerEpoch +
    // expectedBaseHash gate a plan); it is stored here and ADOPTED as the session
    // head documentRevision at AcceptPrepared (head stamps thereafter echo it).
    std::uint64_t plan_document_revision = 0;

    // The plan's OPTIONAL `editedFrom` (SCHEMA §7.2): the timeline step index of the
    // upstream CONTENT edit that triggered this regen. ABSENT (`nullopt`) means "no
    // edit context" — an open-time replay, a rollback, an undo/redo, or a preview —
    // and every ladder resolution then keeps the pre-v2 anchor-decides-ties policy.
    // Present ⇒ refs owned by a step STRICTLY AFTER it resolve against geometry that
    // an upstream edit moved, so their stored anchors are potentially stale and the
    // descriptor-tie veto applies (SCHEMA §10).
    std::optional<std::uint64_t> edited_from;

    // True iff this plan replays onto a basis a restore failed to reproduce, where a
    // stored anchor can be stale. Disables the resolverVersion 5 clean-replay anchor
    // reinforcement (§10; the VF-M5 carve-out it once gated is gone since v6).
    //
    // Carried by the plan's OPTIONAL `checkpointFallbackReplay` (SCHEMA §7.2) and by
    // NOTHING ELSE. It cannot be derived here: an ordinary replay-from-0 and the Rust
    // executor's F12 fallback are byte-identical as plans, and partition emptiness —
    // the discriminator a previous attempt used — is true of every ordinary regen
    // (D5) and so mis-flagged the shipped edit lane.
    bool from_zero_replay = false;

    // SCHEMA §7.2 `baseCheckpoint` (kernel-hardening WP-H): set when this scratch
    // was cloned from the RESTORED-BASE SLOT rather than from the head or from
    // empty, plus the checkpoint it named. `accept_prepared` drops the slot only
    // when it still holds THAT checkpoint — an unconditional drop would throw away
    // a base parked by a restore that arrived after this plan was prepared, which
    // the §7.1 lifetime says belongs to the NEXT plan.
    bool from_restored_base = false;
    std::string base_checkpoint_id;
    std::uint64_t base_checkpoint_step = 0;

    // The plan itself, `{ "ops": [...] }` — the shape `ops::gear_body_op_ids` and
    // `ops::gear_body_infos` read (kernel-hardening WP-I). Carried here because
    // SCHEMA §7.3's gear referenceability classifier is PLAN-DERIVED: a body is a
    // gear body when `body_<opId>` names a `Gear` op of this plan (D1 makes the
    // mapping total), so there is no per-body state to persist and the map is
    // rebuilt on every replay. Empty ⇒ no body is treated as a gear body.
    nlohmann::json plan = nlohmann::json::object();

    // The scratch body state (clone of live at fence time, mutated by ops).
    BodyStore bodies;

    // The scratch element-map partition (clone of live at fence time; rebound by
    // each op's OCCT history).
    elementmap::ElementMapPartition partition;

    // Current ref evidence captured after generic resolution but before an op can
    // consume or tombstone its selected topology. FeaturePattern replays use this
    // transient ledger instead of stale authoring descriptors.
    ResolvedInputEvidenceLedger resolved_input_evidence;

    // Factual builder-history ownership. Pattern-relative roles are derived
    // later; an absent shape is Unknown, never implicit host support.
    TopologyOwnerLedger topology_owners;

    // SCHEMA §7.3 gear referenceability (WP-I): the session's gear-body map at
    // fence time, i.e. the gear bodies this plan INHERITED. `plan` above covers
    // the gear bodies this plan CREATES; a plan-step ref can name either, so
    // both are consulted. Empty for a from-0 plan (D5 clones an empty base).
    std::map<std::string, ops::GearBodyInfo> gear_bodies;

    // Sketches materialized by this plan's Sketch ops — raw Sketch op params keyed
    // by sketchId, in materialization order (a later op reads its profile from
    // here). Intra-plan only; the solver lane owns authoritative sketch state, so
    // these are NOT republished on accept.
    std::vector<std::pair<std::string, nlohmann::json>> sketches;

    // What this plan or preview measured about its shapes. Entries are keyed by the
    // shape itself, so a rollback needs no reset; they are dropped when the ops are
    // done, before the job can be stored.
    kernel::validation::ShapeMemo shape_memo;

    // Prepared meshes too large for the plan's reply, for the `Tessellate` that
    // follows the accept. A dropped job drops them.
    RetainedMeshes retained_meshes;

    // Terminal bookkeeping.
    std::uint64_t prepared_snapshot_id = 0;
    std::optional<std::uint64_t> last_valid_step;  // nullopt ⇒ only the base is valid
    std::string stopped_reason;                    // "completed"|"opFailed"|"needsRepair"
    std::vector<StepResult> per_step;

    // The prepared opaque head token: prefixHashes[lastExecutedIdx] (or the plan's
    // expectedBaseHash when only the base is valid). Echoed as PlanPrepared
    // historyPrefixHash; adopted as the session head on accept.
    std::string history_prefix_hash;

    // The cached PlanPrepared result json, re-returned verbatim if the same jobId
    // is re-sent while still prepared (idempotent request ids — migration plan).
    nlohmann::json prepared_result;
};

}  // namespace onecad::session
