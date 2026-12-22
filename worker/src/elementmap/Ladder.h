// Ladder.h — the resolution-ladder DESCRIPTOR stage (W-WP6, SCHEMA §10).
//
// The full ladder is (SCHEMA §10):
//   1. OCCT history   — Modified/Generated/IsDeleted of the step's live builders.
//                       Handled in ElementMapPartition::apply_history (rebinds
//                       already-tracked elements after an op mutates their body;
//                       a UNIQUE image auto-binds, a scored SPLIT disambiguates).
//   2. Descriptor+anchor matching  — THIS module. Resolves a set of semantic refs
//                       against a body's sub-shapes when there is no history to
//                       consult (a FIRST-SEEN reference, or a repair dry-run):
//                       score every candidate (Scoring.h), pick distinct bindings
//                       with min-cost assignment (Assignment.h), gate on confidence.
//   3. Confidence gate → NeedsRepair  — auto-bind iff score ≥ 0.85 AND margin ≥ 0.10;
//                       otherwise emit NeedsRepair STATE with full typed evidence.
//
// The worker returns FULL evidence per resolution (candidates, per-field
// contributions, score, margin, ladder level, scoringVersion) so the policy can
// later move to Rust. A symmetric tie (equal top scores, margin < 0.10) MUST yield
// NeedsRepair — never a guess (false positive is strictly worse than false negative).
#pragma once

#include <functional>
#include <map>
#include <string>
#include <vector>

#include <TopoDS_Shape.hxx>
#include <gp_Pnt.hxx>

#include "elementmap/Scoring.h"
#include "kernel/elementmap/ElementMap.h"
#include "nlohmann/json.hpp"

namespace onecad::elementmap {

namespace km = onecad::kernel::elementmap;

// One semantic ref to resolve (built from an op input's {primary, intent, anchor},
// SCHEMA §7.3). `has_descriptor` false ⇒ anchor-only resolution.
struct LadderRef {
    std::string ref_id;        // "<opId>.input<i>" (or a repair refId)
    std::string element_id;    // echoed primary.elementId
    km::ElementKind kind = km::ElementKind::Unknown;
    bool has_descriptor = false;
    km::ElementDescriptor descriptor;  // frozen intent.descriptor (evidence)
    AnchorEvidence anchor;
    nlohmann::json anchor_json;  // echo for the NeedsRepair payload
    std::string ui_label;
    // Frozen `intent.descriptor.originSlot` (SCHEMA §7.3 Hole, ONECAD-361): the
    // producer record and sub-feature slot the element was born in. Both empty =
    // no slot claim. Callers holding a topology ledger narrow the candidate pool
    // with it; the ladder itself never reads them.
    std::string origin_record_id;
    std::string origin_slot;
    // Frozen `intent.descriptor.generatorSlot` (SCHEMA §7.5): the Extrude record
    // and profile-derived slot (`side:<entityId>`, `cap:*`, `edge:<a>|<b>`) the
    // element was generated from. Evidence only; callers narrow with it, the
    // ladder never reads it.
    std::string generator_record_id;
    std::string generator_slot;
};

// One scored candidate sub-shape (evidence for the NeedsRepair payload).
struct LadderCandidate {
    std::string topo_key;
    TopoDS_Shape shape;
    double score = 0.0;
    double margin = 0.0;  // this candidate's score − the next-best candidate's score
    gp_Pnt world_pos{0.0, 0.0, 0.0};
    std::string summary;
    std::map<std::string, double> contributions;
};

// Edit context for the descriptor stage (SCHEMA §7.2 `editedFrom` / §10 veto).
//
// The worker cannot tell a CLEAN REPLAY from a POST-EDIT regen by looking at the
// geometry: both hand the ladder a shape plus a set of frozen refs. On a clean
// replay (open-time replay, rollback, undo/redo) the geometry is byte-identical to
// the one the ref was authored against, so a stored anchor sits EXACTLY on its
// element and letting the anchor decide a descriptor tie is correct. After an
// UPSTREAM CONTENT EDIT the geometry moved, so the stored anchor is STALE and a
// congruent twin can sit closer to it than the real element — the anchor deciding
// there is a silent wrong bind (H5-B / review finding B3). Only Rust knows which
// case it is, so it says so in the plan and the worker gates the veto on it.
struct LadderEditContext {
    // True iff the plan carried `editedFrom = k` AND the step owning these refs is
    // strictly AFTER k — or a §7.5 ResolveRefs carried `editContext.postUpstreamEdit`
    // (ONECAD-537), whose refs all resolve against the head. Default false ⇒ pre-v2
    // behaviour, byte for byte.
    bool post_upstream_edit = false;
    // True iff this replay runs on a basis a restore failed to reproduce. Anchors
    // are world-frozen at ref-authoring time, so the v5 clean-replay reinforcement
    // could lift a stale one over the margin there; disable it on that path. The
    // anchor-exact carve-out this gated before resolverVersion 6 is gone (VF-M5).
    //
    // Carried by the plan's OPTIONAL `checkpointFallbackReplay` (SCHEMA §7.2), which
    // only the Rust executor's F12 fallback sets — an ordinary replay-from-0 is
    // indistinguishable as a plan, so this cannot be derived worker-side (ScratchJob.h).
    // Covered end to end by `src-tauri/tests/topology_rebind.rs` (VF-M5 lane D) and at
    // unit level by `worker/tests/test_wp6_ladder.cpp`.
    bool from_zero_replay = false;
};

enum class LadderOutcome { AutoBind, NeedsRepair };

struct LadderResolution {
    std::string ref_id;
    std::string element_id;
    km::ElementKind kind = km::ElementKind::Unknown;
    LadderOutcome outcome = LadderOutcome::NeedsRepair;
    std::string ladder_level = "descriptor";  // the level that decided

    // AutoBind result.
    TopoDS_Shape bound_shape;
    std::string bound_topo_key;
    double score = 0.0;   // assigned candidate confidence
    double margin = 0.0;  // assigned − best alternative for this ref

    // NeedsRepair evidence.
    std::string reason;  // "ambiguous" | "no-candidates" | "low-confidence"
    std::vector<LadderCandidate> candidates;  // sorted desc by score
    nlohmann::json anchor_json;
    std::string ui_label;

    // SCHEMA §9 NeedsRepair payload (STATE, not error), stamped with scoringVersion.
    nlohmann::json to_needs_repair_json() const;
};

// Resolve `refs` against `body_shape` via the descriptor+anchor stage: score every
// candidate, assign distinct bindings optimally (min-cost), gate each on confidence.
// `body_id` labels the resolution (evidence only). Refs of different `kind` draw
// from disjoint candidate pools (a face ref never binds an edge).
//
// `edit` carries the EDIT-SCOPED tie veto (SCHEMA §10, resolverVersion 2). Its
// default — no edit context — reproduces the resolverVersion-1 policy exactly.
//
// `admissible` (OPTIONAL, kernel-hardening WP-I) is a per-candidate
// ADMISSIBILITY predicate applied while the pool is ENUMERATED: a sub-shape it
// rejects is not a candidate at all, so a ref that could only have matched it
// halts with the genuine ladder outcome `no-candidates` rather than a
// synthesized item. SCHEMA §7.3's gear referenceability is its only caller —
// refused tooth faces leave the pool before scoring, which is what keeps
// "a stored ref on a tooth flank halts" a LADDER outcome. An empty function
// (the default) admits everything and is byte-identical to the pre-WP-I pool.
//
// `ref_admissible` (OPTIONAL, ONECAD-361) is indexed like `refs`: entry `i`, when
// set, narrows ref `i` alone (SCHEMA §7.3 Hole `originSlot`). The pool and the
// min-cost distinct assignment stay shared across all refs of a kind, so mixing
// narrowed and unnarrowed refs never lets two refs bind one shape. A missing or
// empty entry admits the whole pool.
using CandidateFilter = std::function<bool(const TopoDS_Shape&)>;

// Resolver-v5 clean-replay refinement for the below-margin anchor decision.
// Exposed so its safety matrix is pinned without incidental OCCT enumeration.
bool clean_replay_anchor_reinforcement(const LadderEditContext& edit,
                                       double assigned_descriptor_score,
                                       const std::vector<double>& rival_descriptor_scores,
                                       double winner_distance, double nearest_rival_distance);

std::vector<LadderResolution> resolve_descriptor_stage(const TopoDS_Shape& body_shape,
                                                       const std::string& body_id,
                                                       const std::vector<LadderRef>& refs,
                                                       const LadderEditContext& edit = {},
                                                       const CandidateFilter& admissible = {},
                                                       const std::vector<CandidateFilter>& ref_admissible = {});

// The one-line human summary the ladder puts on every `candidates[]` entry
// ("planar face, area~800mm2"). Exposed so an OP-BUILT §9 item (the Chamfer
// `legacyReferenceFace` halt, SCHEMA §9) offers its candidates in the SAME style
// the ladder's own items use — a repair UI must not have to tell them apart.
std::string candidate_summary(km::ElementKind kind, const km::ElementDescriptor& d);

// Build a LadderRef from one op input JSON object ({primary, intent, anchor},
// SCHEMA §7.3). `ref_id` names it. `kind_hint` is the resolved element kind. The
// frozen intent.descriptor is parsed when present (structured object); a string
// placeholder or absent descriptor ⇒ anchor-only.
LadderRef ladder_ref_from_input(const nlohmann::json& input, const std::string& ref_id);

}  // namespace onecad::elementmap
