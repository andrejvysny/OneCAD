<!-- Status: DESIGN ONLY, not implemented. Produced 2026-12-10 by a read-only design pass
     (two independent WP5 designs, a draft-policy design, two protocol audits and an
     adversarial critique) against HEAD 2ec11c20. Every package that edits protocol/SCHEMA.md
     needs a fixture bump and cross-track sign-off under SCHEMA §13 before implementation.
     Citations marked [R]/[I] were not re-verified; re-verify before acting. -->

# Batch C plan: WP5 topology-owner history and Extrude draft policy V2

## How to read this plan

- **I ran nothing and edited nothing.** No build, CTest target, fixture or Rust replay was run, so no gate result is reported here.
- **Evidence is marked in three tiers.**
  - **[V]** means I read the cited file:line myself in this session.
  - **[R]** means the designs or audits reported it and I did not re-check it.
  - **[I]** means inference, or OCCT behaviour that is not proven in this repo.

**What I verified this session [V]:**

- **Point slots pass through every successor.**
  - `classify_kind` gives each non-IsSame `Modified` image of a `before` root that root as a predecessor (`worker/src/ops/TopologyHistory.cpp:157-166`).
  - The "split root hands its slot to none" rule exists only inside the `birth_roots` / `root_slots` loop (`TopologyHistory.cpp:178-210`).
  - `apply_topology_history` gives each successor the full inherited claim and clears only `pristine` (`worker/src/session/TopologyOrigins.h:252-257`).
  - `origin_slot_filter` checks state, producer, slot and scope, and never `pristine` (`TopologyOrigins.h:276-287`).
  - Body-level slot dedup covers Generator slots only (`TopologyOrigins.h:122-146`).
- **Ledger apply** erases every touched body first and skips bodies with a duplicate history or a non-`Proven` one (`TopologyOrigins.h:230-246`).
  - Predecessor lookup is hard-wired to `history.body_id` (`:250`, `:254`).
  - Births always take `op_id` as producer (`:261-262`; `TopologyBirth` has no producer field, `:174-179`).
- **`TopologyBodyHistory`** is `{body_id, coverage=Unproven, survivors, successors, births, conflicts}` (`TopologyOrigins.h:188-195`).
- **A conflict on a root drops its source-identity row** (`worker/src/session/SourceHistory.h:29-32`).
- **Shell** keeps the `MakeThickSolid` builder alive (`worker/src/ops/ShellOp.cpp:196-208`). It feeds the builder to `partition.apply_history` and emits no `topology_history` (`:246-249`).
- **Boolean:**
  - Kept tools are deep copies (`worker/src/ops/BooleanOp.cpp:206`).
  - Multi-tool Intersect is precombined (`:211-222`).
  - Open-manifold Add/Intersect may replace `builder` via `normalize_boolean_internals` (`:250-256`).
- **`ComposedHistory`** has a multi-predecessor constructor (`worker/src/elementmap/ComposedHistory.h:94-97`).
- **Extrude boolean history** is guarded on `ctx.bodies.get(target_id)` (`worker/src/ops/ExtrudeOp.cpp:1378`), so split children get none.
- **Extrude reads `regionIdentityVersion` after `find_sketch`** returns `REF_UNRESOLVED` (`ExtrudeOp.cpp:963-972`).
- **§13 rules** (`protocol/SCHEMA.md:6563-6565`):
  - Any change to SCHEMA.md or to a serde/nlohmann schema requires a `protocol/fixtures/` bump plus worker + Rust + orchestrator sign-off.
  - Lockstep is the shipping rule; `ONECAD_WORKER_PATH` is a dev/test seam only (`:6566-6578`).
- **§10:** "gate is closed (a later Boolean/Shell/Transform erased provenance" (`SCHEMA.md:6372`). A slotted ref without an admitted candidate halts `no-candidates` (`:6344-6354`).
- **Paths exist:**
  - `crates/onecad-app/tests/{shell_suppressed_upstream.rs, topology_rebind.rs, hole_points/identity.rs, preview_extrude_draft.rs, feature_pattern_integration.rs}`
  - `protocol/fixtures/{hole_points, extrude_generator_slot, offset_face_v2_unchanged, offset_face_v3_reblend, circular_pattern_lineage, boolean_multi_tool}.ndjson`
  - `canonical_hole_points` and `canonical_extrude_generator_slot` registrations at `worker/tests/CMakeLists.txt:991` and `:1001`.

**Consequence of §13 for this plan.** No package that changes SCHEMA text is "text-only, safe". Any SCHEMA edit needs a fixture bump and sign-off.

---

## 1. WP5: chosen design

### 1.1 Synthesis decisions

**Grafted from Design A**
- Per-op adapters reuse the existing classifier (`modified_body_history` / `created_body_history`).
- The `old_target` capture for Revolve.
- The M1 cross-body inheritance idea (repaired below).

**Grafted from Design B**
- The identity-first consumer analysis.
- The "under-claim, never over-claim" rule.
- The compose ≡ sequential-apply property test, but only as an oracle for multi-stage adapters.
- `predecessor_body_id` naming for splits.

**Rejected**

| Item | Source | Reason |
|---|---|---|
| Boolean tool outputs as births | B, D2 | False producer claim: it relabels upstream Hole/Extrude faces and drops their slot (audit H3) |
| Ledger-level `compose_body_histories` | B, D1 | Its uniqueness diverges from sequential apply (critique S4). OCCT-level composition with every root declared through the multi-predecessor constructor is cheaper |
| `accounted_vanishing` certificate as written | B, D3.3 | It makes Shell and whole-face Cuts permanently Unproven (critique §2) |
| `copy_id` instance slots | B, D4 | Instance index is not stable identity (critique S3); also FeaturePattern host-support risk |
| M2 demotion-to-birth | A | Asserts Shell as producer of a face with real lineage, which is the same objection as H3. A conflict instead drops the source row [V `SourceHistory.h:29-32`]. Replaced by **slot stripping at ledger apply** |
| B D3.1 positive `OffsetFacesFromShapes` membership guard | B | A membership miss falls back to successor, so the guard fails open [I, critique S1] |
| Golden per-kind OCCT counts as oracles | A row 0; B T4 pin | Platform-fragile; use invariants |
| "Pristine survivors through Boolean keep the generator gate open" | A, B | Not true after normalization: it deep-copies, so nothing is IsSame (critique F-c [R]) |

**Two slot rules (the H1/S1 fix), stated precisely**

- **R-SAME (strict).** A prior **Point** slot is kept only by an output that is an **IsSame survivor** of the slot-holding root. Every successor gets the producer claim with the slot stripped.
- **R-ONE (single image).** A prior Point slot is kept by an output only if its root has **exactly one live image** in the result body, whether survivor or successor.

They differ. When a root has an IsSame survivor **plus** one modified image:
- R-SAME keeps the slot on the survivor;
- R-ONE gives it to **neither**.

**Per-op choice:**

| Ops | Rule | Consequence |
|---|---|---|
| Shell, OffsetFace | R-SAME and R-ONE together | A rebuilt hole wall is always slotless. An OffsetFace move of a hole wall therefore always fails closed: slotted refs go `no-candidates` |
| Boolean, Revolve-boolean, Pattern fused, Mirror fused, split children | R-ONE | A single trimmed hole wall keeps its slot. A wall split into fragments loses it |

**Mechanism.** Add an apply-time per-history option, `PointSlotPolicy {Inherit, SingleImage, SurvivorOnly}`, on `TopologyBodyHistory`.
- `apply_topology_history` counts live images per predecessor root across survivors and successors of that history, then strips `claim.slot` when `scope==Point` and the policy says so.
- Producer and state stay `Known`.
- Default `Inherit` leaves today's emitters (Extrude, Hole, Fillet) byte-for-byte unchanged.
- Turning `SingleImage` on globally changes existing Extrude-Cut / Hole-split outcomes. That is a separate sign-off item (§3).

**`partition.apply_history` must keep receiving exactly today's builder object.** Any widened `before`, or any multi-predecessor `ComposedHistory`, is a **separate object** used only for the ledger. Every WP5 package includes **"all existing fixtures pass byte-identical"** as acceptance.

---

### 1.2 Packages, in priority order

#### WP5-P0: Probe and pin census (no behaviour change). Size S, ~150 LOC tests.

**Files**
- New `worker/tests/test_topology_history_probe.cpp`, with stderr dumps for the probe; not registered as a gate.
- A grep census of erase-after-op assertions in:
  - `crates/onecad-app/tests/shell_suppressed_upstream.rs`, `topology_rebind.rs`, `hole_points/identity.rs`, `feature_pattern_integration*`;
  - `worker/tests/test_source_capture.cpp` [R l.133-163].

**Probe dumps** `IsSame` / `Modified` / `Generated` / `IsDeleted` for:
- kept faces, **closing faces**, and through-hole and blind-hole walls under `MakeThickSolid`;
- the current Shell partition delta (critique F-e: a wrong relabel there is a pre-existing bug and must be filed separately);
- Boolean Cut/Add, before and after normalization;
- a 3-instance fused LinearPattern;
- a fused Mirror;
- `ComposedHistory` pass-through for a root introduced at stage *i* (critique S5).

**Branches on the result**

| Probe shows | Consequence |
|---|---|
| (a) Hole walls are IsSame survivors under Shell | P2 can promise "Hole → Shell → consumer binds" |
| (b) Hole walls are rebuilt | P2 can promise **only negative invariants**. The headline flow still ends `no-candidates`. Population A/B is not fixed for Shell; say so in release notes |
| (c) `Modified(closing face)` hits a live face | The closing-face exclusion in P2 is mandatory, not defensive |

**Wire:** none. **Rust:** none. **Acceptance:** none (evidence only).

---

#### WP5-P1: Ledger mechanisms, plus Revolve-boolean (lowest-risk emitter). Size M, ~250 LOC C++ plus tests.

**Files**
- `worker/src/session/TopologyOrigins.h`, adding to `TopologyBodyHistory`:
  - `PointSlotPolicy point_slot_policy = Inherit`;
  - `std::vector<std::string> inherit_from` (empty ⇒ `{body_id}`); `inherit_origin` searches `prior` under each listed id with the existing order-insensitive merge.
- `worker/src/ops/TopologyHistory.{h,cpp}`: optional `excluded_roots` (an IsSame set dropped from the predecessor scan, used for Shell closing faces).
- `worker/src/ops/RevolveOp.cpp:395-437`:
  - capture `const TopoDS_Shape old_target = target_rec->geom;` **before** `publish_boolean_result` (audit H5 [R]: `BodyStore::create` returns the same record);
  - emit `modified_body_history(target_id, old_target, br.shape, *builder, referenceable_topology(tool_shape))` under the Extrude guard pattern [V `ExtrudeOp.cpp:1378`];
  - policy `SingleImage`; no generator slots.

**Wire:** none in bytes. Revolve-boolean refs now narrow, so SCHEMA §10 text plus §14 are needed. This is batched into P2's single SCHEMA change, because §13 requires a fixture bump per change.

**Acceptance (worker CTest, invariant oracles):**
1. Unit tests on synthetic histories for each policy: R-SAME, R-ONE, `inherit_from` merge with two disagreeing Known producers giving Ambiguous, and `Inherit` byte-identical to today.
2. Hole on body → Revolve Cut through it, no split: the hole wall's slot is held by **exactly one** IsSame class; revolved faces are `Known(revolve)` with no slot.
3. All existing `canonical_*` and `harness_*` fixtures pass unchanged.

---

#### WP5-P2: Shell, plus SCHEMA text, §14 entry and the new fixture. Size M, ~200 LOC plus a fixture.

**Files**
- `ShellOp.cpp:246-250`:
  - `out.topology_history.push_back(modified_body_history(target_id, target_shape, result, *builder, {}, nullptr, nullptr))`;
  - with `excluded_roots = builder->MakeOffset().ClosingFaces()` [R `BRepOffset_MakeOffset.hxx:114-115`] and `point_slot_policy = SurvivorOnly`;
  - Generator slots on successors are already narrowing-withheld because they are non-pristine (§10).
- Fallback if P0 shows an inconsistent `Modified`: an `OffsetImageHistory`-style adapter [R `OffsetFaceOp.cpp:239-325`].
- `protocol/SCHEMA.md`:
  - **§10 l.6372:** the gate closes only when history is absent or Unproven.
  - **§7.3 Shell note:** records topology-owner history; Point slots survive only on IsSame survivors; closing-face lineage is never inherited.
  - **§7.3 ledger paragraph [R l.3190-3196]:** `inherit_from` and the slot policies.
  - **Document `SOURCE_FACE_IDENTITY_PARTIAL`.** It is wire-visible and missing from SCHEMA (audit [R]), and its firing set changes.
  - **§14 entry:** "additive, no wire change, `resolverVersion` 6", behaviour change listed per op.
- New `protocol/fixtures/hole_shell_origin_slot.ndjson`: Hole(2 points) → Shell → `AcquireElementIds`.
  - Register `canonical_hole_shell_origin_slot` beside `canonical_hole_points` (`worker/tests/CMakeLists.txt:991`).
  - Add a Rust `fixture_replay::replay` test, modelled on `crates/onecad-app/tests/hole_points.rs`.
  - Expected descriptor: `originSlot` present iff P0 branch (a).

**Rust:** none in code [R descriptor transport is closed and stores descriptors verbatim, `descriptor.rs:18,48-66`].

**Acceptance (all assert identity invariants, never scores):**
1. **Worker:**
   - no output that is not IsSame to the hole wall carries `(hole, p_k)`;
   - each `(hole, p_k)` is held by ≤ 1 IsSame class;
   - the closing face's claim is absent and no live face inherits it;
   - the inner offset wall and rim are `Known(shell)` with no slot, or `Unknown`.
2. **Rust real-worker (`ONECAD_REQUIRE_WORKER=1`):**
   - Sketch → Extrude → Hole(V3, 2 points) → Shell → Chamfer on hole-2's rim; edit hole-1's position. The chamfer never lands on hole-1 or the offset wall, and the outcome is in {Ok(hole-2), NeedsRepair}.
   - Same flow, edit hole-2's radius to `3−t`. **Never** binds the offset wall (critique S1 scenario).
   - Save → fresh worker → reopen gives the same claims and the same repair set.
3. **Population A** (Shell inserted between Hole and an existing consumer): under branch (a) it binds; under (b) it stays `no-candidates` (deterministic, no regression).
4. **Imported critical face → Shell:** source row kept iff the 1:1 `IsEqual` image exists [R `SourceHistory.h:25-63`].
5. **Regression:** `shell_suppressed_upstream.rs` and `topology_rebind.rs` pass, or the flips are listed explicitly from the P0 census.

---

#### WP5-P3: Standalone Boolean. Size M, ~200 LOC.

**Files:** `BooleanOp.cpp:224-321`.

**Ledger-only `before`**
- `before` = compound {`old_target`} ∪ consumed (not kept) tool shapes.
- `inherit_from = {target_id} ∪ consumed tool ids`. `prior` is snapshotted before the tool erase [V `TopologyOrigins.h:233`].
- This fixes the A M1 no-op (audit H2 / critique F-b).

**Kept tools** are deep copies, so tool-side outputs are omitted and stay Unknown.

**Intersect with more than one tool** (precombined): tool side stays Unknown.

**After normalization:** use the post-normalization `builder` [V `:250-256`]; expect no pristine survivors.

**Policy:** `SingleImage`.

**Wire:** covered by P2's §14 if they ship together; otherwise its own §14 line plus a fixture bump.

**Acceptance:**
- Cut with a consumed tool that carries a Hole: tool-side hole wall keeps `(hole, slot)` iff it has one image.
- Coplanar two-producer merge gives Ambiguous.
- Kept-tool case: tool-side count of Unknown equals the tool's face count in the result.
- Normalized Add: zero pristine claims.
- `boolean_multi_tool.ndjson` byte-identical.

---

#### WP5-P4: Split children in `publish_boolean_result`. Size M, ~150 LOC.

**Files**
- `worker/src/ops/OpCommon.cpp:1004-1041`: add parameters `old_target` and `tool_roots`.
- Callers in Extrude, Revolve and Boolean.

**Per child `k`:**
- `modified_body_history(child_id, old_target, solid_k, *builder, tool_roots)`;
- `inherit_from = {target_id}`;
- policy `SingleImage` (applied within the child).

**Source rows still drop on split.** That is deliberate: a 1:1 identity is unproven across a split.

**Acceptance:**
- Extrude Cut splitting a holed plate: each child classifies only its own shapes; the parent's claims are gone.
- A hole wall wholly in child 1 keeps its slot.
- A wall cut across children is slotless in both.

---

#### WP5-P5: Pattern V2 fused, then Mirror fused. Size L, ~300 LOC.

**Files**
- `PatternOp.cpp:130-203`: one ledger-only `ComposedHistory({source} ∪ instance copies, final)` using the multi-predecessor constructor [V `ComposedHistory.h:94-97`]. `add_stage` runs per fuse while the builder is alive.
- `MirrorOp.cpp:74-95`: hoist `fuse` out of its branch; `inherit_from={source_id}`; mirrored roots as `birth_roots`.

**Instance copies** are `birth_roots`, so they become `Known(pattern)` with no slot. A source-plus-copy merge becomes a conflict (critique S5).

**Policy:** `SingleImage`.

**Gate:** P0 must have shown that stage-*i* roots pass through earlier stages. Otherwise instance faces are Unknown; that is fail-closed, so state it.

**Acceptance:**
- Exactly one history per body.
- Source hole slots unique.
- Copy faces carry no slot.
- 360° coincident instance faces are Ambiguous.
- FeaturePattern-over-pattern-host outcomes unchanged (`feature_pattern_integration.rs`).
- `circular_pattern_lineage.ndjson` byte-identical.

---

#### WP5-P6: OffsetFace. Size S, ~60 LOC.

**Blocked** on the owner decision about asserted `add_modified` lineage [R `ComposedHistory.h:112-133`].

**Recommended:**
- Legacy path: pass `OffsetImageHistory`.
- V3: pass `composed`.
- Both with `SurvivorOnly`. The moved face is a non-pristine successor with **no** Point slot.

**Acceptance:** `offset_face_v2_unchanged` and `offset_face_v3_reblend` byte-identical, plus the slot-strip invariant.

---

#### WP5-P7: Copies (Pattern unfused/legacy, Mirror unfused, Transform copy, Gear). Size M.

- `created_body_history` throughout: births with no slot.
- **Gear first needs the `add_origin` hashed-index fix**, because the linear scan is O(n²) [R `TopologyOrigins.h:67-82, 149-155`]. Alternatively, restrict births to `gear_element_referenceable` shapes.
- **Perf tests** (128-instance pattern, 400-tooth gear) run CPU-isolated, outside the default suite.
- `gear_face_refusal.ndjson` must stay byte-identical.

---

#### Deferred, out of Batch C
- `copy_id` instance slots: they need a normative instance identity (critique S3) and a FeaturePattern review.
- The vanishing certificate: reconsider only with a positive-`IsDeleted` exemption, after P0 data.
- Re-promotion UX for refs authored after Shell with no slot frozen.

---

## 2. Extrude draft policy V2

### 2.1 Packages

#### D0: Fix existing evidence drift. Size S.

- **Drift:** the catch paths emit `{draft:{angleDeg}}`, but SCHEMA specifies `{angleDeg, eligibleFaces, addedFaces}` [R `ExtrudeOp.cpp:~900-910`, `SCHEMA.md:1783`].
- **Fix:** choose code or text, and add the **first** draft NDJSON fixture, `protocol/fixtures/extrude_draft_legacy.ndjson`. Today no fixture covers draft [R].
- **Wire:** SCHEMA text or worker evidence bytes change, so this needs a fixture bump and sign-off.

#### D1: Version axis, refusal and fence (no new geometry). Size M.

**Rust** (`crates/onecad-core/src/document/record.rs`):
- Add `result_policy_version: Option<u8>` to `ExtrudeParams` (`:1393-1420` [R]), with the `LinearPatternParams` attributes (`:1895-1900`).
- Add `EXTRUDE_RESULT_POLICY_VERSION: u8 = 2`.
- `validate` accepts any `u8`.
- Non-`u8` values (`"2"`, `2.5`, `256`) fail document load, as Hole and Pattern do. SCHEMA must say so (audit hazard 1).

**Authoring**
- Stamp `Some(2)` only at `crates/onecad-interaction/src/session.rs:26`, the only non-test authoring site [R audit].
- About 134 test literals need updating [R]. Keep `None` for `native_plate_support/profile.rs:201` (reference record 0xfac0108) and `onecad-mesh-fixture/src/part.rs:164`.

**Worker**
- Read `params.resultPolicyVersion` **before** `find_sketch` [V that `find_sketch` is at `ExtrudeOp.cpp:963`].
- Any value other than integer `2`, including `1`, refuses with `OP_FAILED` plus `UNSUPPORTED_EXTRUDE_RESULT_POLICY_VERSION`, `stage:"preflight"`, even at zero draft.
- Use a new emitter, because `draft_refusal` hard-codes `stage:"build"` [R `:915-924`].
- Evidence `{policyVersion}` is a new shape and needs SCHEMA text. Hole emits none [R].

**Hello:** add capability `op.extrude.resultPolicy2` (`WorkerRuntime.cpp:109-110` [R]) and the §6 Hello example.

**Fence:** new `crates/onecad-app/src/worker/extrude_policy.rs`, modelled on `boolean_tools.rs`.
- Wired at `manager.rs:2069/2583` and `crates/onecad-app/src/worker/manager/preview_plan.rs:104,116` (corrected path [R]).
- Keys on `is_some()`, not `== Some(2)`.
- Also scans FeaturePattern `sourceOps` [R `FeaturePatternValidation.cpp:26-67`].

**SCHEMA**
- §7.3 example and field text.
- Code-table row.
- §13: name this field beside `checkpointFallbackReplay`, as a correctness-silent field when absent.
- §14.
- Document the old-app downgrade hazard: the field sits in `extra`, is forwarded, and is silently run as legacy. It cannot be fixed retroactively.

**Fixture:** `protocol/fixtures/extrude_draft_policy.ndjson`, registered as `canonical_extrude_draft_policy`, plus a Rust replay. Cases:
- version absent at θ≠0 (legacy pin);
- `1`, `3`, `"2"` refused at θ=0 (raw plan lane only).

**Acceptance:**
- serde round-trips: absent, `2`, `4`;
- the numeric-parameter re-edit (`onecad-interaction/src/numeric_parameter.rs`) preserves the version;
- undo/redo and FeaturePattern copies preserve it;
- the fence returns `Protocol` for an old-worker Hello (dev seam);
- preview and commit refuse identically.

#### D2: `apply_draft_v2` geometry. Size L.

**Step 0:** red probe T0, a circle with $r=5$, $h=10$, $\theta=5^\circ$. Cylinder drafting is never reached today [R `:808`]. If OCCT 8.0.1 fails, D2 stops and V2 must refuse curved walls by name.

**Classification**
- Cap, planar wall, coaxial cylinder, or unsupported.
- **Hole vs boss is decided by the material normal** (surface D1 cross product, flipped by orientation, dotted with the radial vector), **not** by face orientation (critique §4).
- Ellipse, B-spline or skewed walls refuse with `EXTRUDE_DRAFT_WALL_UNSUPPORTED` before any `Add`.

**Pre-checks (deterministic, conservative)**
- **Apex collapse:** with $s=+1$ for a boss and $s=-1$ for a hole, the far radius is

  $$r_f = r - s\,h\tan\theta$$

  Refuse when $r_f \le$ authoring resolution.
- **Loop clearance** (new): minimum loop-to-loop distance $d_{\min}$ on the sketch plane, from `BRepExtrema_DistShapeShape` over wires. Refuse when

  $$d_{\min} \le 2\,h\,\lvert\tan\theta\rvert + \varepsilon_{\text{auth}}$$

  This covers wall collision, which the volume sign cannot detect.
- **Post-build:** face, edge and vertex counts equal the input counts (the header forbids topology change [R hxx:55-58]), plus the existing `invalid_shape_reason`.

**Add and build**
- `TopExp_Explorer` order, skipping faces already in a `ConnectedFaces` chain.
- The accepted set must **equal** the wall set.
- Reuse the `NO_FACE_ACCEPTED` / `PARTIAL_ACCEPTANCE` / `BUILD_FAILED` codes (+`Status()`).

**Proof**
- Unique `Modified(f)` per wall.
- Planar successor: normal turned by $\lvert\theta\rvert$.
- Cone successor: semi-angle $\lvert\theta\rvert$, base radius $r$.
- Signed rule $n'\cdot d = \sin\theta$ [I: must be pinned by T0/T1 for inner walls].
- Volume direction within the SCHEMA measured-error bound [R `:1748-1770`].

**Legacy `apply_draft` stays byte-untouched.**

**Acceptance (`QueryMassProperties` only, never mesh volume):**
- **T1, the only legacy-vs-V2 discriminator:** a $W\times H$ rectangle with a hole of radius $r$, $\pm5^\circ$. The prismatoid rule is exact:

  $$V=\tfrac{h}{6}\Big(A(0)+4A\big(\tfrac h2\big)+A(h)\Big)$$

  $$A(z)=(W-2z\tan\theta)(H-2z\tan\theta)-\pi\,(r+z\tan\theta)^2$$

- Legacy pin T2 for the same profile.
- T6: ellipse refused.
- T7: collapse refused.
- New clearance-refusal case.
- T10: the generator slot `side:<circleEntityId>` holds on the cone [I].
- 0xfac0108 unchanged.
- Determinism over two runs.
- T4/T5 (tangent chains) show nothing unless the arcs are analytic, and legacy may already draft them through tangent propagation. Do not count them as V2 evidence.
- Extend the D1 fixture with V2 rectangle-with-hole Ok and V2 ellipse refused.

#### D3: Inspector UX. Size S.

- An explicit "Upgrade draft policy" action that writes `2`. No upgrade-on-edit.
- A legacy badge. It must take `regionIdentityVersion` into account: polygonized legacy regions have no curved edges [R `SCHEMA.md:822`].

---

## 3. Decisions

### Needs owner and cross-track sign-off (each changes SCHEMA text or wire bytes; §13 [V])

1. The WP5 §10/§7.3/§14 behaviour change: provenance survives Shell, Boolean, Revolve, Pattern, Mirror, OffsetFace and splits; `resolverVersion` stays 6; new fixture `hole_shell_origin_slot`.
2. Documenting `SOURCE_FACE_IDENTITY_PARTIAL` in SCHEMA.
3. **Enabling `SingleImage` for existing emitters** (Extrude Cut, Hole, Fillet). This fixes a pre-existing silent fragment choice but flips today's split-hole outcomes to `no-candidates`.
4. Slot strip vs conflict for Shell non-survivor images. Recommendation: strip, keep the producer.
5. Promoting OffsetFace V3 asserted lineage (P6).
6. The Extrude `resultPolicyVersion` name, field, codes, evidence shape, Hello capability and §13 classification (D1).
7. Collapse code: reuse `BUILD_FAILED` (recommended) or add `WALL_COLLAPSE`. Also the new clearance refusal code, or reuse.
8. Whether to fix the D0 drift in code or in text.
9. Whether to add the optional legacy warning `EXTRUDE_DRAFT_LEGACY_WALLS_UNDRAFTED`, which changes legacy bytes. Recommendation: no.
10. How V2 combines with legacy (polygonized) regions: draft the chords, or refuse V2 without a region identity version.
11. Deferring `copy_id`, and whether Batch C may ship Shell under P0 branch (b), which gives negative invariants only.

### Safe to proceed now (no SCHEMA or wire change)

- WP5-P0 probes and the pin census.
- The P1 ledger mechanisms with default `Inherit`, plus unit tests.
- Draft T0 red probe.
- The Rust `ExtrudeParams` field and test-literal updates, held unmerged until decision 6.
- The `add_origin` hashed-index refactor.

Even Revolve-boolean emission changes §10 outcomes, so it ships with the P2 SCHEMA batch.

---

## 4. Risks

| # | Risk | Mitigation |
|---|---|---|
| 1 | **Shell may not be fixed at all.** If hole walls are rebuilt, the safe rules leave them slotless | P0 branch; release notes |
| 2 | **Silent wrong bind** through Point slots, because `originSlot` ignores `pristine` [V] | Slot policies, and the S1 "radius 3−t" negative test |
| 3 | **Partition and ElementId drift** if a widened `before` or a multi-root `ComposedHistory` leaks into `partition.apply_history` | Separate objects; byte-identical fixtures |
| 4 | **Builder lifetime:** the Mirror and Pattern fuse builders are scoped [R] | Hoist them; querying a dead builder is UB |
| 5 | **Generator gate reopens on new reach** (R2 of B) | Sweep `topology_rebind.rs` and corpus executor results |
| 6 | **Post-edit score below 0.85** still gives NeedsRepair | Accept it; never loosen |
| 7 | **Ledger cost** on large patterns and gears | Indexed `add_origin`; isolated perf runs |
| 8 | **Platform variance** between conda-Linux and macOS OCCT builds, and parallel BOP | Invariant oracles only |
| 9 | **Draft:** OCCT cylinder drafting unproven; tangent-chain propagation can make legacy equal V2; old app silently runs legacy (irreversible); FeaturePattern sourceOps bypass of the fence; non-`u8` versions make documents unloadable | T0 first; T1 as the discriminator; documented hazard; fence on `sourceOps`; SCHEMA note on non-`u8` loading |

**Files central to the plan**
- `worker/src/session/TopologyOrigins.h`
- `worker/src/ops/TopologyHistory.cpp`
- `worker/src/ops/ShellOp.cpp`
- `worker/src/ops/BooleanOp.cpp`
- `worker/src/ops/RevolveOp.cpp`
- `worker/src/ops/OpCommon.cpp`
- `worker/src/ops/PatternOp.cpp`
- `worker/src/ops/MirrorOp.cpp`
- `worker/src/ops/ExtrudeOp.cpp`
- `worker/src/elementmap/ComposedHistory.h`
- `worker/src/session/SourceHistory.h`
- `protocol/SCHEMA.md`
- `worker/tests/CMakeLists.txt`
- `crates/onecad-core/src/document/record.rs`
- `crates/onecad-interaction/src/session.rs`
- `crates/onecad-app/src/worker/manager/preview_plan.rs`
