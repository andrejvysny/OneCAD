# Worker unit + integration tests.

# --- Frame codec unit test (encode/decode + partial reads via a pipe) ---
add_executable(test_frame_roundtrip test_frame_roundtrip.cpp)
target_link_libraries(test_frame_roundtrip PRIVATE worker_core)
add_test(NAME frame_roundtrip COMMAND test_frame_roundtrip)

add_executable(test_common_internals test_common_internals.cpp)
target_link_libraries(test_common_internals PRIVATE worker_core)
add_test(NAME common_internals COMMAND test_common_internals)

add_executable(test_native_union_refusal test_native_union_refusal.cpp)
target_link_libraries(test_native_union_refusal PRIVATE worker_core)
add_test(NAME native_union_refusal COMMAND test_native_union_refusal)

# --- W-WP3b: NORMATIVE region-id cross-check vs the Rust reference impl ---
add_executable(test_region_id test_region_id.cpp)
target_link_libraries(test_region_id PRIVATE worker_core)
add_test(NAME region_id_crosscheck COMMAND test_region_id)

# --- Canonical selectable planar cells + strict region/profile identity. ---
add_executable(test_region_table test_region_table.cpp)
target_link_libraries(test_region_table PRIVATE worker_core)
add_test(NAME region_table COMMAND test_region_table)

# --- WP-S1: a refused profile names WHICH entities are at fault (SCHEMA §7.4). ---
add_executable(test_sketch_region_diagnostics test_sketch_region_diagnostics.cpp)
target_link_libraries(test_sketch_region_diagnostics PRIVATE worker_core)
add_test(NAME sketch_region_diagnostics COMMAND test_sketch_region_diagnostics)

# --- Construction geometry is solved but never bounds a region (SCHEMA §7.3). ---
add_executable(test_sketch_construction test_sketch_construction.cpp)
target_link_libraries(test_sketch_construction PRIVATE worker_core)
add_test(NAME sketch_construction COMMAND test_sketch_construction)

# --- Ellipse on the solver lane: the WireSketch branch, the naive-DOF fallback,
#     the normalization echo, and the corpus (i) `regions_ellipse` area oracle. ---
add_executable(test_sketch_ellipse test_sketch_ellipse.cpp)
target_link_libraries(test_sketch_ellipse PRIVATE worker_core)
add_test(NAME sketch_ellipse COMMAND test_sketch_ellipse)

add_executable(test_sketch_center_refs test_sketch_center_refs.cpp)
target_link_libraries(test_sketch_center_refs PRIVATE worker_core)
add_test(NAME sketch_center_refs COMMAND test_sketch_center_refs)

# --- W0b: `referenceLocked` host-face geometry — the wire flag + child
#     inheritance, region participation (the contrast with `construction`), the
#     tag-0 solver pins, and the now-reachable edit guards. ---
add_executable(test_sketch_reference_locked test_sketch_reference_locked.cpp)
target_link_libraries(test_sketch_reference_locked PRIVATE worker_core)
add_test(NAME sketch_reference_locked COMMAND test_sketch_reference_locked)

# --- W0b: arc endpoints as REAL solver points — the `<id>.start`/`<id>.end`
#     handles, the internal (tag 0) ArcRules coupling, and the welded-slot DOF. ---
add_executable(test_sketch_arc_endpoints test_sketch_arc_endpoints.cpp)
target_link_libraries(test_sketch_arc_endpoints PRIVATE worker_core)
add_test(NAME sketch_arc_endpoints COMMAND test_sketch_arc_endpoints)

add_executable(test_solver_parameter_order test_solver_parameter_order.cpp)
target_link_libraries(test_solver_parameter_order PRIVATE worker_core)
add_test(NAME solver_parameter_order COMMAND test_solver_parameter_order)

# --- SCHEMA §7.4 `entityStates`: the PER-ENTITY constrained state. The ownership
#     union (a Line owns no parameter, an Arc is pinned down by nine), the
#     conflict projection, the reference-lock pins, the ellipse OMISSION (the
#     NDJSON matcher is subset-only and cannot assert an absent key), and the
#     gesture-fixed rule that keeps the map off SolveDrag. ---
add_executable(test_sketch_entity_states test_sketch_entity_states.cpp)
target_link_libraries(test_sketch_entity_states PRIVATE worker_core)
add_test(NAME sketch_entity_states COMMAND test_sketch_entity_states)

# --- SNAP P3: the POINT-PAIR axis alignments (HorizontalPoints/VerticalPoints):
#     error/DOF, the solver actually moving a point onto the alignment, the loud
#     unresolved-handle failure, and applicability for two points. ---
add_executable(test_sketch_point_axis test_sketch_point_axis.cpp)
target_link_libraries(test_sketch_point_axis PRIVATE worker_core)
add_test(NAME sketch_point_axis COMMAND test_sketch_point_axis)

# --- SP-2 W1: the generalized drag entry `Sketch::solveWithTargets` (point AND
#     radius targets, explicit pin set, advisory tag(−1) drives) + the
#     `entityPointIds` handle-order map SCHEMA §7.4's gesture kinds build on. ---
add_executable(test_solve_with_targets test_solve_with_targets.cpp)
target_link_libraries(test_solve_with_targets PRIVATE worker_core)
add_test(NAME solve_with_targets COMMAND test_solve_with_targets)

# --- SP-2 W2: the SCHEMA §7.4 gesture KINDS on the solver lane — the per-kind
#     pin sets, the grab-derived offsets, the degenerate guards the lane owns
#     (MIN_GEOMETRY_SIZE radius floor, MIN_ARC_SWEEP refusal) and the additive
#     `curves` channel. Drives the real verbs through Dispatcher::dispatch_once. ---
add_executable(test_sketch_drag_kinds test_sketch_drag_kinds.cpp)
target_link_libraries(test_sketch_drag_kinds PRIVATE worker_core)
add_test(NAME sketch_drag_kinds COMMAND test_sketch_drag_kinds)

# --- SKETCH-ON-FACE W1a: face-boundary projector + `ProjectFaceBoundary` verb
#     (SCHEMA §7.6). Unit-level projector calls over self-built OCCT shapes PLUS
#     verb-level calls through the handler (in-process, real OCCT). ---
add_executable(test_face_projection test_face_projection.cpp)
target_link_libraries(test_face_projection PRIVATE worker_core)
add_test(NAME face_projection COMMAND test_face_projection)

# --- WP-P: the `ProjectToSketchPlane` curve rules (`sketch/EdgeProjector`,
#     SCHEMA §7.6). Everything the canonical fixture cannot hold: the irrational
#     `minorR = r*cos(theta)` at three angles, both radius-relative threshold
#     brackets, the two refusals no plan can reach (`degenerate`,
#     `faceNotPlanar`), the EMPTY-buffer atomicity of a refusal, the
#     `faceOutline` == `ProjectFaceBoundary faceOnly` equality at the projector,
#     and the `projectedHash` reference digests. ---
add_executable(test_edge_projector test_edge_projector.cpp)
target_link_libraries(test_edge_projector PRIVATE worker_core)
add_test(NAME edge_projector COMMAND test_edge_projector)

# --- WP-C1: exact mass properties verb (SCHEMA §7.5). Analytic solids with
#     self-derived expectations + the read-only/determinism invariants. ---
add_executable(test_mass_properties test_mass_properties.cpp)
target_link_libraries(test_mass_properties PRIVATE worker_core)
add_test(NAME mass_properties COMMAND test_mass_properties)

# --- Region preview fill: holes subtracted + the bridge-interiority invariant
#     the frontend ring derivation depends on (pure 2D, no OCCT). ---
add_executable(test_polygon_fill test_polygon_fill.cpp)
target_link_libraries(test_polygon_fill PRIVATE worker_core)
add_test(NAME polygon_fill COMMAND test_polygon_fill)

# --- GEAR-GENERATOR G0: involute tooth math (pure C++, no OCCT), checked
#     against an oracle generated by running the actual upstream
#     freecad.gears pygears.involute_tooth module. ---
add_executable(test_gear_math_involute test_gear_math_involute.cpp)
target_link_libraries(test_gear_math_involute PRIVATE worker_core)
add_test(NAME gear_math_involute COMMAND test_gear_math_involute)

# --- GEAR-GENERATOR G0: GT/HTD timing-belt pulley arc math (pure C++, no
#     OCCT). Pinned against upstream's arc algebra for all 7 belt sections,
#     plus continuity + tooth-wrap invariants over a parameter sweep. ---
add_executable(test_gear_math_timing test_gear_math_timing.cpp)
target_link_libraries(test_gear_math_timing PRIVATE worker_core)
add_test(NAME gear_math_timing COMMAND test_gear_math_timing)

# --- GEAR-GENERATOR G0: T-profile timing pulley math. Flank endpoints are
#     solved in closed form (line-circle) rather than by upstream's scipy
#     minimiser, so the oracle is exact and upstream agreement is asserted
#     only to that minimiser's own convergence error. ---
add_executable(test_gear_math_timing_t test_gear_math_timing_t.cpp)
target_link_libraries(test_gear_math_timing_t PRIVATE worker_core)
add_test(NAME gear_math_timing_t COMMAND test_gear_math_timing_t)

# --- GEAR-GENERATOR G0: lantern (pin/roller) gear math. Pins the offset-
#     involute flank AND the property that the tooth-root solve finds the
#     meaningful root, never the spurious phi=0 one upstream's unguarded
#     scipy call could return. ---
add_executable(test_gear_math_lantern test_gear_math_lantern.cpp)
target_link_libraries(test_gear_math_lantern PRIVATE worker_core)
add_test(NAME gear_math_lantern COMMAND test_gear_math_lantern)

# --- GEAR-GENERATOR G0: ZA worm thread cross-section. Pins the trapezoid
#     stations, the cylinder wrap, and the exact identity that a thread spans
#     one angular pitch regardless of head/clearance/pressure angle. ---
add_executable(test_gear_math_worm test_gear_math_worm.cpp)
target_link_libraries(test_gear_math_worm PRIVATE worker_core)
add_test(NAME gear_math_worm COMMAND test_gear_math_worm)

# --- MODEL-OPS W3: drag-time preview verb — exactness + the "leaves no trace"
#     invariant (in-process, real OCCT). ---
add_executable(test_preview_op test_preview_op.cpp)
target_link_libraries(test_preview_op PRIVATE worker_core)
add_test(NAME preview_op COMMAND test_preview_op)

add_executable(test_loft test_loft.cpp)
target_link_libraries(test_loft PRIVATE worker_core)
add_test(NAME loft COMMAND test_loft)

# --- ONECAD-369: full-replay edit preview (SCHEMA §7.6 PreviewPlan) — the
#     "publishes nothing" invariant, the read-only fence, mesh scope and budget. ---
add_executable(test_preview_plan test_preview_plan.cpp)
target_link_libraries(test_preview_plan PRIVATE worker_core)
add_test(NAME preview_plan COMMAND test_preview_plan)

# --- W-WP3b: solver-lane latest-wins mailbox (drives the real worker) ---
add_executable(test_solver_latest_wins test_solver_latest_wins.cpp)
target_link_libraries(test_solver_latest_wins PRIVATE worker_core)
add_test(NAME solver_latest_wins
         COMMAND test_solver_latest_wins $<TARGET_FILE:onecad-worker>)

# Redundant solves must keep stdout frame-only, even when stdio flushes at exit.
add_executable(test_solver_stdout_hygiene test_solver_stdout_hygiene.cpp)
target_link_libraries(test_solver_stdout_hygiene PRIVATE worker_core)
add_test(NAME solver_stdout_hygiene
         COMMAND test_solver_stdout_hygiene $<TARGET_FILE:onecad-worker>)
set_tests_properties(solver_stdout_hygiene PROPERTIES TIMEOUT 30)

# Kernel audit 2026-11-11 finding 20 — a frame holding a number that overflows a
# double (1e400) is a malformed frame: no response, clean exit 2, never SIGABRT.
add_executable(test_frame_nonfinite test_frame_nonfinite.cpp)
target_link_libraries(test_frame_nonfinite PRIVATE worker_core)
add_test(NAME frame_nonfinite COMMAND test_frame_nonfinite $<TARGET_FILE:onecad-worker>)
set_tests_properties(frame_nonfinite PROPERTIES TIMEOUT 60)

# Kernel audit 2026-11-11 finding 25 — every opType the executor dispatches is
# announced in hello `capabilities` (op.sweep / op.gear / op.featurePattern were not).
add_executable(test_hello_capabilities test_hello_capabilities.cpp)
target_link_libraries(test_hello_capabilities PRIVATE worker_core)
add_test(NAME hello_capabilities COMMAND test_hello_capabilities $<TARGET_FILE:onecad-worker>)
set_tests_properties(hello_capabilities PROPERTIES TIMEOUT 120)

# ---------------------------------------------------------------------------
# W-WP4: session + transactional ExecutePlan (SCHEMA §7.1/§7.2), STUB ops.
# ---------------------------------------------------------------------------

# Hashing primitives unit test — SHA-256 anchor (== Rust HistoryPrefixHash::empty)
# + FNV-1a signatures. Keep asserts/CHECKs live regardless of build type.
add_executable(test_hashing test_hashing.cpp)
target_link_libraries(test_hashing PRIVATE worker_core)
add_test(NAME hashing COMMAND test_hashing)

# ExecutePlan machinery driven against the real worker binary: cancellation,
# the crash chaos drill, two-lane liveness, and cross-run determinism.
foreach(_t executeplan_cancel executeplan_crash concurrent_lanes executeplan_determinism)
    add_executable(test_${_t} test_${_t}.cpp)
    target_link_libraries(test_${_t} PRIVATE worker_core)
    add_test(NAME ${_t} COMMAND test_${_t} $<TARGET_FILE:onecad-worker>)
endforeach()

# Kernel-hardening WP-H: the Dispatcher serialization fallback (wire fidelity +
# frame kind) and the PlanExecutor hazards (late cancel strands a scratch, a
# throwing tessellation artifact fails the whole plan). `fallback_payload` pins
# what the two substitute frames SAY (§3.4) and the producer-side NaN sanitiser;
# `restored_base` pins the §7.7 restored-base slot, the §7.2 `baseCheckpoint`
# fence case and the §7.6 OPTIONAL reader fence (incl. "a refused export writes
# no file", which the sequential NDJSON harness cannot assert).
foreach(_t dispatcher_fallback executor_hazards fallback_payload restored_base)
    add_executable(test_${_t} test_${_t}.cpp)
    target_link_libraries(test_${_t} PRIVATE worker_core)
    add_test(NAME ${_t} COMMAND test_${_t})
endforeach()

# The §7.1 status thread needs the REAL worker binary for half of its proof (the
# production GetWorkerHead result shape while `Debug.Busy` holds the kernel lane).
add_executable(test_status_thread test_status_thread.cpp)
target_link_libraries(test_status_thread PRIVATE worker_core)
add_test(NAME status_thread COMMAND test_status_thread $<TARGET_FILE:onecad-worker>)

# A plan measures each exact shape once (kernel/validation/ShapeMemo.h) and meshes each
# body once (session/RetainedMeshes.h), with answers equal to fresh ones; a checkpoint
# keeps the shapes of its step whatever is built on it (session/PrivateShapes.h).
foreach(_t shape_memo retained_meshes checkpoint_shapes)
    add_executable(test_${_t} test_${_t}.cpp)
    target_link_libraries(test_${_t} PRIVATE worker_core)
    add_test(NAME ${_t} COMMAND test_${_t})
endforeach()

# --- W-WP5: real OCCT op numerics + ElementMap V2 history + MESH1 (in-process) ---
foreach(_t wp5_plan wp5_partition_history wp5_mesh1)
    add_executable(test_${_t} test_${_t}.cpp)
    target_link_libraries(test_${_t} PRIVATE worker_core)
    add_test(NAME ${_t} COMMAND test_${_t})
endforeach()

# Curved display mesh policy: Fine must stay visibly smoother than transient
# coarse, including selected-edge polylines.
add_executable(test_tessellation_quality test_tessellation_quality.cpp)
target_link_libraries(test_tessellation_quality PRIVATE worker_core)
add_test(NAME tessellation_quality COMMAND test_tessellation_quality)

# ONECAD-61: vertex normals follow the surface; poles, apexes and located faces included.
add_executable(test_surface_normals test_surface_normals.cpp)
target_link_libraries(test_surface_normals PRIVATE worker_core)
add_test(NAME surface_normals COMMAND test_surface_normals)

# ONECAD-391B: a point two faces share is one position in the mesh, whatever location
# each face carries, so an f32-exact weld closes a closed solid.
add_executable(test_shared_nodes test_shared_nodes.cpp)
target_link_libraries(test_shared_nodes PRIVATE worker_core)
add_test(NAME shared_nodes COMMAND test_shared_nodes)

# ONECAD-60: edge polylines hold the tier's chordal bound where one midpoint probe
# sees nothing (symmetric S-curves); line and circle points stay exactly as they were.
add_executable(test_edge_sampling test_edge_sampling.cpp)
target_link_libraries(test_edge_sampling PRIVATE worker_core)
add_test(NAME edge_sampling COMMAND test_edge_sampling)

# --- W-WP6: resolution-ladder calibration + new ops + fast-mode ordering (finding 3)
#     + STEP export (in-process, real OCCT). ---
foreach(_t wp6_ladder wp6_ops wp6_extrude wp6_faststode wp6_exportstep wp6_meshexport wp6_split wp6_checkpoint)
    add_executable(test_${_t} test_${_t}.cpp)
    target_link_libraries(test_${_t} PRIVATE worker_core)
    add_test(NAME ${_t} COMMAND test_${_t})
endforeach()

add_executable(test_topology_origins test_topology_origins.cpp)
target_link_libraries(test_topology_origins PRIVATE worker_core)
add_test(NAME topology_origins COMMAND test_topology_origins)

# Component Library WP-C: the §7.8 `ExtractPrismProfile` verb and the geometry it
# measures — the exact section area / length / ratio, the named refusals, and the
# POSE INDEPENDENCE proof (the same stick rotated 37° about its own axis
# canonicalises to the same FACE — to rounding, ~2e-15 mm; a rotation and its
# canonical undo are not bit-exact, so byte equality is asserted for the same
# input twice instead). The fixtures pin the protocol shape; the millimetres and
# the frame-selection proof live here.
add_executable(test_extract_prism_profile test_extract_prism_profile.cpp)
target_link_libraries(test_extract_prism_profile PRIVATE worker_core)
add_test(NAME extract_prism_profile COMMAND test_extract_prism_profile)

# WP0.6: a requested draft must be applied or NAMED-refused, never silently
# dropped. Carries the circular-profile red probe the work package mandates.
add_executable(test_extrude_draft test_extrude_draft.cpp)
target_link_libraries(test_extrude_draft PRIVATE worker_core)
add_test(NAME extrude_draft COMMAND test_extrude_draft)

# WP5: exact `ToFace` termination on a TILTED planar target — analytic volumes
# across the tilt range and both ends of the model scale, the named refusals for
# curved / uncovered / degenerate targets, and preview==commit. The parallel
# ToFace path is pinned separately by test_wp6_extrude and is untouched here.
add_executable(test_extrude_toface_tilted test_extrude_toface_tilted.cpp)
target_link_libraries(test_extrude_toface_tilted PRIVATE worker_core)
add_test(NAME extrude_toface_tilted COMMAND test_extrude_toface_tilted)

# Kernel audit 2026-11-11 finding 6 — a two-direction ToFace leg whose RESOLVED
# distance lands on the other side is refused (EXTRUDE_TWO_DIRECTION_LEG_WRONG_SIDE);
# correct-side and single-direction backward ToFace controls keep their volumes.
add_executable(test_extrude_two_direction_side test_extrude_two_direction_side.cpp)
target_link_libraries(test_extrude_two_direction_side PRIVATE worker_core)
add_test(NAME extrude_two_direction_side COMMAND test_extrude_two_direction_side)

# WP1 G1: Extrude's Blind-distance and ToFace-coincidence guards, asserted AT the
# authoring-resolution boundary. Every other extrude refusal case sits at 0, which
# any threshold refuses, so none of them can prove the guards still read the
# precision context.
add_executable(test_extrude_precision_boundary test_extrude_precision_boundary.cpp)
target_link_libraries(test_extrude_precision_boundary PRIVATE worker_core)
add_test(NAME extrude_precision_boundary COMMAND test_extrude_precision_boundary)

# F0: oversized Fillet/Chamfer must refuse without fallback geometry or state
# mutation. Also emits deterministic NDJSON for the 7.9.3 comparison artifact.
add_executable(test_edge_op_failure test_edge_op_failure.cpp)
target_link_libraries(test_edge_op_failure PRIVATE worker_core)
add_test(NAME edge_op_failure COMMAND test_edge_op_failure)

# F2: the frozen tangent closure is valid only while our deterministic chainer
# agrees exactly with both OCCT local-operation contour implementations.
add_executable(test_edge_contours test_edge_contours.cpp)
target_link_libraries(test_edge_contours PRIVATE worker_core)
add_test(NAME edge_contours COMMAND test_edge_contours)

add_executable(test_prepare_edge_op test_prepare_edge_op.cpp)
target_link_libraries(test_prepare_edge_op PRIVATE worker_core)
add_test(NAME prepare_edge_op COMMAND test_prepare_edge_op)

# WP4 verb half: the §7.6 feasible-range query. `test_fillet_range` proves the
# kernel MEASURES the frontier; this proves the verb reports the measurement in
# the promised shape, and drives `derive_edge_op_range` directly for the island
# and overflow cases no fixture geometry produces.
add_executable(test_analyze_edge_op_range test_analyze_edge_op_range.cpp)
target_link_libraries(test_analyze_edge_op_range PRIVATE worker_core)
add_test(NAME analyze_edge_op_range COMMAND test_analyze_edge_op_range)

# The identity harness for GeometryPrecisionContext. Asserts every accessor
# against the INLINED literal it is going to replace, so a later call-site move
# that reds a suite is provably the move and not the number. Must stay green
# with zero digest movement at every gate of the precision migration.
add_executable(test_geometry_precision test_geometry_precision.cpp)
target_link_libraries(test_geometry_precision PRIVATE worker_core)
add_test(NAME geometry_precision COMMAND test_geometry_precision)

# WP1-G3: the micro-edge / sliver-face census. Walks a fixed catalog x 4 scales
# x 2 placements, PRINTS the table (the table is the gate deliverable) and
# asserts the detector stays silent on all of it, plus two constructed defects it
# must catch. `deep_audit` is deliberately not the measurement lane — its output
# is inside kernelbench's normalized digest. A dirty census blocks WP1-G4 from
# enabling any `PublicationPolicy` micro-topology bound. Generates a STEP fixture
# into the system temp dir (tests/step_fixture_util.h), so no WORKING_DIRECTORY.
add_executable(test_micro_topology_census test_micro_topology_census.cpp)
target_link_libraries(test_micro_topology_census PRIVATE worker_core)
add_test(NAME micro_topology_census COMMAND test_micro_topology_census)

# F1: constant-radius fillet construction, structured failure evidence, OCCT
# history, and non-gating simulation/vertex characterization.
foreach(_t fillet_builder fillet_diagnostics fillet_history fillet_characterization blend_recognizer)
    add_executable(test_${_t} test_${_t}.cpp)
    target_link_libraries(test_${_t} PRIVATE worker_core)
    add_test(NAME ${_t} COMMAND test_${_t})
endforeach()

# WP-G: the fillet-acceptance envelope (SCHEMA §7.3 amendment, in progress).
# Promoted from the wpg scratchpad probe into a tracked, asserting ctest —
# measured RED on cases 1-2 (approximated blends) until the kernel change
# lands; cases 3/4/5/5b already pass.
add_executable(test_fillet_acceptance_envelope test_fillet_acceptance_envelope.cpp)
target_link_libraries(test_fillet_acceptance_envelope PRIVATE worker_core)
add_test(NAME fillet_acceptance_envelope COMMAND test_fillet_acceptance_envelope)

# WP4 kernel half: `FilletRangeAnalyzer`. Brackets the feasible radius/distance
# range by running REAL builds as the oracle, ports kernelbench's staged search,
# and pins the measured bounds per fixture. Also carries the probe-cost
# measurement `kDefaultProbeBudget` is derived from — the `COST` line.
add_executable(test_fillet_range test_fillet_range.cpp)
target_link_libraries(test_fillet_range PRIVATE worker_core)
add_test(NAME fillet_range COMMAND test_fillet_range)

# WP-G: SCHEMA §7.3 "Chamfer parity" — Chamfer now publishes under Fillet's
# output-tolerance ceiling. Asserts the two ops derive the SAME number and pins
# the headroom OCCT actually uses; a refusing case is not constructible (see the
# file header for the measurements that establish that).
add_executable(test_chamfer_publication_ceiling test_chamfer_publication_ceiling.cpp)
target_link_libraries(test_chamfer_publication_ceiling PRIVATE worker_core)
add_test(NAME chamfer_publication_ceiling COMMAND test_chamfer_publication_ceiling)

# WP-G: SCHEMA §7.3 acceptance as a PURE decision. Injects contour evidence
# directly so every branch is covered — including the two OCCT cannot be asked
# to produce on demand (a fit coarser than the authoring resolution, a 1 %
# curvature error) and the normative ORDER of the three rules.
add_executable(test_fillet_budget_decision test_fillet_budget_decision.cpp)
target_link_libraries(test_fillet_budget_decision PRIVATE worker_core)
add_test(NAME fillet_budget_decision COMMAND test_fillet_budget_decision)

# WP-G: SCHEMA §7.6 remnant floor. A probe that BUILDS and publishes but leaves
# sub-resolution topology is a NON-success, so `bestKnownMax` stops steering
# onto it (finding fillet-chamfer-2). Contract assertions plus an independent
# re-measurement of the smallest face/edge; the pinned numbers live in
# `test_fillet_range`.
add_executable(test_fillet_remnant_floor test_fillet_remnant_floor.cpp)
target_link_libraries(test_fillet_remnant_floor PRIVATE worker_core)
add_test(NAME fillet_remnant_floor COMMAND test_fillet_remnant_floor)

# WP3 C1: the ANALYTIC blend proof. A real fillet is Proved, a cylinder at the
# wrong axis distance is Failed, and a B-spline that the production sampler
# measures as a perfect constant-radius blend is Unknown — the refusal the
# direct-modelling path needs before it may destroy a face.
add_executable(test_blend_analytic test_blend_analytic.cpp)
target_link_libraries(test_blend_analytic PRIVATE worker_core)
add_test(NAME blend_analytic COMMAND test_blend_analytic)

# WP3 C2: `BlendSamplingBudget` zero-drift proof. The default budget reproduces
# the exact sample/boundary counts Fillet and kernelbench measure today.
add_executable(test_blend_budget test_blend_budget.cpp)
target_link_libraries(test_blend_budget PRIVATE worker_core)
add_test(NAME blend_budget COMMAND test_blend_budget)

# WP3 C3: `ComposedHistory`. Drives the real defeature -> offset -> re-fillet
# chain, CHARACTERIZES the three `BRepTools_History` facts the composition
# depends on (removal propagation, intermediate-key retention, Modified-vs-
# Generated survival), and asserts the composed contract: transients are
# unanswerable, successor lists are deterministic and final-ordinal sorted,
# and `is_deleted` fires on positive evidence only.
add_executable(test_composed_history test_composed_history.cpp)
target_link_libraries(test_composed_history PRIVATE worker_core)
add_test(NAME composed_history COMMAND test_composed_history)

# WP3 C4: `BlendReconstruction` — the suppress -> reblend engine, not wired to any
# op. The IDENTITY ROUND TRIP (suppress then rebuild at the same radius with no
# offset between) must reproduce the body to 1e-9 relative volume with an identical
# face count, in both signs of convexity; if that is red nothing downstream is
# trustworthy. Also pins the characterized two-stage tolerance cap and asserts each
# refusal path BY REASON CODE.
add_executable(test_blend_reconstruction test_blend_reconstruction.cpp)
target_link_libraries(test_blend_reconstruction PRIVATE worker_core)
add_test(NAME blend_reconstruction COMMAND test_blend_reconstruction)

# --- OFFSET-FACE Phase 0: OCCT selective-offset go/no-go spike (pure OCCT,
#     characterizes BRepOffset_MakeOffset per-face behavior before the op is
#     built; see the plan's Phase-0 gate). ---
add_executable(test_offsetface_spike test_offsetface_spike.cpp)
target_link_libraries(test_offsetface_spike PRIVATE worker_core)
add_test(NAME offsetface_spike COMMAND test_offsetface_spike)

# Imported-blend direct-model reconstruction spike: recognize a history-free
# constant-radius fillet, suppress it, and prove the sharp support body is restored.
add_executable(test_offsetface_reblend_spike test_offsetface_reblend_spike.cpp)
target_link_libraries(test_offsetface_reblend_spike PRIVATE worker_core)
add_test(NAME offsetface_reblend_spike COMMAND test_offsetface_reblend_spike)

# --- OFFSET-FACE W1: the `op.offsetFace` executor (SCHEMA §7.3) + the read-only
#     `PrepareOffsetFace` authoring handshake (§7.6). Exact analytic volumes/radii,
#     the σ-convention regression, the tangent-closure guard (incl. the 0.75° draft
#     counterexample), every trap the postconditions exist for, the offset-image
#     history rebind, and the verb's refusals / fence / determinism. In-process,
#     real OCCT. ---
add_executable(test_offsetface test_offsetface.cpp)
target_link_libraries(test_offsetface PRIVATE worker_core)
add_test(NAME offsetface COMMAND test_offsetface)

# --- WP3 C5: `op.offsetFace` at `resultPolicyVersion: 3` — the blend-aware closure
#     and the suppress -> offset -> reblend pipeline. Asserts the canonical side-face
#     push (V3 1191.4159265 with the corner still R2), the SAME record at V2 still
#     producing 1405.6637 (zero legacy drift), V3 == V2 wherever no blend is in the
#     closure, the wire-observable identity outcomes, the named refusals and
#     determinism. In-process, real OCCT. ---
add_executable(test_offsetface_reblend test_offsetface_reblend.cpp)
target_link_libraries(test_offsetface_reblend PRIVATE worker_core)
add_test(NAME offsetface_reblend COMMAND test_offsetface_reblend)

# --- WP3 C6: the ADVERSARIAL CORPUS for `op.offsetFace` at
#     `resultPolicyVersion: 3`. Split from test_offsetface_reblend.cpp (which is the
#     CONTRACT — the exact volumes that must never move) because the combined file
#     would run past 1900 lines. This one is the corpus: the decoys (chamfer,
#     user-authored quarter-round rib, partially-trimmed round, variable-radius and
#     torus blends), the conditioning cases (0.01 mm and 10 m scale, +1e6 mm from
#     origin, imported-STEP-style inflated tolerances), the BrepCodec persistence
#     round trip, and the first MULTI-BLEND engagement. In-process, real OCCT. ---
add_executable(test_offsetface_corpus test_offsetface_corpus.cpp)
target_link_libraries(test_offsetface_corpus PRIVATE worker_core)
add_test(NAME offsetface_corpus COMMAND test_offsetface_corpus)

# --- MODEL-HARDEN W3: Revolve boolean-mode multi-solid split-children parity
#     (`body_<opId>:<k>`, SCHEMA §7.2) — in-process, real OCCT. ---
add_executable(test_revolve_split test_revolve_split.cpp)
target_link_libraries(test_revolve_split PRIVATE worker_core)
add_test(NAME revolve_split COMMAND test_revolve_split)

# --- MODEL-HARDEN review follow-up: Revolve boolean-mode SINGLE-solid branches of
#     publish_boolean_result (Add/Cut-miss/Intersect) — the counterpart to
#     test_revolve_split's multi-solid Cut. In-process, real OCCT. ---
add_executable(test_revolve_boolean_modes test_revolve_boolean_modes.cpp)
target_link_libraries(test_revolve_boolean_modes PRIVATE worker_core)
add_test(NAME revolve_boolean_modes COMMAND test_revolve_boolean_modes)

# --- P0: standalone Boolean must refuse, not publish, a zero-solid result. ---
add_executable(test_boolean_empty test_boolean_empty.cpp)
target_link_libraries(test_boolean_empty PRIVATE worker_core)
add_test(NAME boolean_empty COMMAND test_boolean_empty)

# --- P4: standalone Boolean Intersect fixtures (overlap, containment, identity,
#     touching). ---
add_executable(test_boolean_intersect test_boolean_intersect.cpp)
target_link_libraries(test_boolean_intersect PRIVATE worker_core)
add_test(NAME boolean_intersect COMMAND test_boolean_intersect)

# ONECAD-362: multi-tool / retained-tool Boolean (SCHEMA §7.3) — analytic
# volumes, lifecycle events, history-based participation refusals.
add_executable(test_boolean_multi_tool test_boolean_multi_tool.cpp)
target_link_libraries(test_boolean_multi_tool PRIVATE worker_core)
add_test(NAME boolean_multi_tool COMMAND test_boolean_multi_tool)

# --- M6a: breadth ops (Shell / Linear+Circular pattern / MirrorBody) numerics. ---
add_executable(test_m6a_ops test_m6a_ops.cpp)
target_link_libraries(test_m6a_ops PRIVATE worker_core)
add_test(NAME m6a_ops COMMAND test_m6a_ops)

# Kernel audit 2026-11-11 finding 9 + review hypothesis — a five-opening shell (a
# valid six-face plate) publishes; a through-hole body stays an honest refusal and a
# kernel construction failure carries SHELL_CONSTRUCTION_FAILED.
add_executable(test_shell_openings test_shell_openings.cpp)
target_link_libraries(test_shell_openings PRIVATE worker_core)
add_test(NAME shell_openings COMMAND test_shell_openings)

# ONECAD-243 — a single-solid compound target shells like the bare solid; the
# tangent-fillet opening no-op and the through-hole construction failure refuse with
# messages naming the measured opening facts, the predecessor intact.
add_executable(test_shell_named_refusals test_shell_named_refusals.cpp)
target_link_libraries(test_shell_named_refusals PRIVATE worker_core)
add_test(NAME shell_named_refusals COMMAND test_shell_named_refusals)

add_executable(test_shell_coplanar_patch test_shell_coplanar_patch.cpp)
target_link_libraries(test_shell_coplanar_patch PRIVATE worker_core)
add_test(NAME shell_coplanar_patch COMMAND test_shell_coplanar_patch)

add_executable(test_shell_connected_opening test_shell_connected_opening.cpp)
target_link_libraries(test_shell_connected_opening PRIVATE worker_core)
add_test(NAME shell_connected_opening COMMAND test_shell_connected_opening)

# --- P3 Pattern V2: ExecutePlan lifecycle must preserve source and create only
#     transformed ordinal children. ---
add_executable(test_pattern_v2_plan test_pattern_v2_plan.cpp)
target_link_libraries(test_pattern_v2_plan PRIVATE worker_core)
add_test(NAME pattern_v2_plan COMMAND test_pattern_v2_plan)

# --- WP-C T3: `Hole` numerics — EXACT analytic volumes (through-all / blind /
#     counterbore / countersink) against the exact BRep via GProp, the point
#     re-projection fences, the non-planar-seat + cb/cs guards, and bit-equal
#     determinism. In-process, real OCCT. ---
add_executable(test_hole_op test_hole_op.cpp)
target_link_libraries(test_hole_op PRIVATE worker_core)
add_test(NAME hole_op COMMAND test_hole_op)
# ONECAD-361: ordered multi-point Hole (`resultPolicyVersion: 3`) — analytic
# volumes, preflight refusals, per-point ledger slots, slot-narrowed ladder.
add_executable(test_hole_points test_hole_points.cpp)
target_link_libraries(test_hole_points PRIVATE worker_core)
add_test(NAME hole_points COMMAND test_hole_points)

# Extrude generator-provenance slots (SlotScope::Generator) in the topology
# ledger: face/edge attribution, uniqueness drops, Boolean Add inheritance.
add_executable(test_generator_slots test_generator_slots.cpp)
target_link_libraries(test_generator_slots PRIVATE worker_core)
add_test(NAME generator_slots COMMAND test_generator_slots)

add_executable(test_feature_pattern test_feature_pattern.cpp)
target_link_libraries(test_feature_pattern PRIVATE worker_core)
add_test(NAME feature_pattern COMMAND test_feature_pattern)

# ONECAD-538: Linear spacing / Circular axis offset swept to DBL_MAX is refused
# by name (FEATURE_PATTERN_EXTENT_OUT_OF_RANGE) instead of crashing OCCT.
add_executable(test_feature_pattern_extent test_feature_pattern_extent.cpp)
target_link_libraries(test_feature_pattern_extent PRIVATE worker_core)
add_test(NAME feature_pattern_extent COMMAND test_feature_pattern_extent)

# --- COMPONENT-LIBRARY WP-0.2: `PlaceComponent` numerics — the hardcoded M6
#     SHCS generator's exact analytic volume, rigid-placement invariance, and
#     the P0-scope refusals (non-generator source, empty generatorId).
#     In-process, real OCCT. ---
add_executable(test_component_ops test_component_ops.cpp)
target_link_libraries(test_component_ops PRIVATE worker_core)
add_test(NAME component_ops COMMAND test_component_ops)

# --- COMPONENT-LIBRARY P3 WP-3.1: `solve_mate_placement` numeric parity
#     against `placementSolver.test.ts`'s own cases. Pure math, no OCCT
#     session needed. ---
add_executable(test_component_mate_solver test_component_mate_solver.cpp)
target_link_libraries(test_component_mate_solver PRIVATE worker_core)
add_test(NAME component_mate_solver COMMAND test_component_mate_solver)

# --- COMPONENT-LIBRARY P3 WP-3.1: mate re-seat on regen (spec §5.5) — reseat
#     on move, no-op within epsilon, NeedsRepair on a vanished target, VF-M7
#     cross-body parity. In-process, real OCCT. ---
add_executable(test_component_mate_reseat test_component_mate_reseat.cpp)
target_link_libraries(test_component_mate_reseat PRIVATE worker_core)
add_test(NAME component_mate_reseat COMMAND test_component_mate_reseat)

# --- COMPONENT-LIBRARY WP-3.2: the `embedded` / `document` blob source kinds and
#     the `ExportGeometry` verb that bakes them — export a published body, place
#     the bytes back, and pin every refusal (2 solids, wrong/absent format pin,
#     unmaterialized blob, unknown codec/kind). In-process, real OCCT. ---
# --- WP-I I0(c): gear referenceability through the REAL mint
#     (`Session::bind_element_ids`), not the advisory `AcquireElementIds`
#     refusal — a tooth flank must not become a persistent ElementId; the bore
#     and the end caps must (SCHEMA §7.3 allow-list). In-process, real OCCT. ---
add_executable(test_gear_referenceability test_gear_referenceability.cpp)
target_link_libraries(test_gear_referenceability PRIVATE worker_core)
add_test(NAME gear_referenceability COMMAND test_gear_referenceability)

add_executable(test_component_blob_source test_component_blob_source.cpp)
target_link_libraries(test_component_blob_source PRIVATE worker_core)
add_test(NAME component_blob_source COMMAND test_component_blob_source)

# --- COMPONENT-LIBRARY WP-A1: the per-family generator dispatch and the seed
#     catalog's dimension tables — one exact analytic volume per family (values
#     hardcoded FROM THE SOURCE, never read back out of the table), the
#     partial/full thread split, the loud unknown-generator and unknown-size
#     refusals, and a builds-at-every-seeded-size sweep. In-process, real OCCT.
#     COMPONENT-LIBRARY WP-F2 extends it with the ISO 15 bearing + NEMA stepper
#     families (exact volume + bounding-box dimensions per family). ---
add_executable(test_component_generators test_component_generators.cpp)
target_link_libraries(test_component_generators PRIVATE worker_core)
add_test(NAME component_generators COMMAND test_component_generators)

# --- VF-M7: an ElementMap entry minted on body A must never bind a face of body B.
#     Hole + Shell against two DIFFERENT bodies, asserted by exact analytic volume
#     (silent wrong drill / wrong seat / wrong shell wall). In-process, real OCCT. ---
add_executable(test_cross_body_element_ref test_cross_body_element_ref.cpp)
target_link_libraries(test_cross_body_element_ref PRIVATE worker_core)
add_test(NAME cross_body_element_ref COMMAND test_cross_body_element_ref)

# --- HISTORY-HARDEN H4 / VF-M3: `AcquireElementIds` refuses what it cannot honestly
#     resolve — a stale `snapshotId` (REF_UNRESOLVED) and an anchor fallback whose
#     world point is nowhere near the candidate it "won". In-process, real OCCT. ---
add_executable(test_element_identity_gate test_element_identity_gate.cpp)
target_link_libraries(test_element_identity_gate PRIVATE worker_core)
add_test(NAME element_identity_gate COMMAND test_element_identity_gate)

# --- WP-B W0: `TransformBody` numerics (exact bbox/volume, the normative T∘R
#     order, §2 copy ordinals) + the element-map placement migration
#     (`apply_placement`: level-1 rebind with ZERO scoring, anchors moved by
#     exactly the trsf). In-process, real OCCT. ---
add_executable(test_transform_body test_transform_body.cpp)
target_link_libraries(test_transform_body PRIVATE worker_core)
add_test(NAME transform_body COMMAND test_transform_body)

# --- STEP-IMPORT WP-A W0: the pure STEP read core. Both binaries GENERATE their
#     own STEP fixtures at run time (see tests/step_fixture_util.h) — nothing
#     binary is committed — so they need a writable working directory; CTest runs
#     them in ${CMAKE_CURRENT_BINARY_DIR}. test_step_read_determinism re-executes
#     ITSELF (argv[0] + "digest <fixture>") for the cross-process probe, so it
#     must stay a single self-contained binary with no extra COMMAND args. ---
foreach(_t step_read step_read_determinism)
    add_executable(test_${_t} test_${_t}.cpp)
    target_link_libraries(test_${_t} PRIVATE worker_core)
    add_test(NAME ${_t} COMMAND test_${_t})
    set_tests_properties(${_t} PROPERTIES WORKING_DIRECTORY ${CMAKE_CURRENT_BINARY_DIR})
endforeach()

# --- STEP-IMPORT WP-A W1: the `ImportStep` op through a real ExecutePlan
#     transaction (both codecs) + the read-only `InspectStep` verb and its brep
#     conversion lane. Generates its own STEP fixtures into the system temp dir
#     (see tests/step_fixture_util.h), so no WORKING_DIRECTORY is needed. ---
add_executable(test_import_step test_import_step.cpp)
target_link_libraries(test_import_step PRIVATE worker_core)
add_test(NAME import_step COMMAND test_import_step)

# Kernel audit 2026-11-11 finding 15 — a STEP root that yields solids AND open
# shells / free faces imports only the solids and names the loss
# (STEP_GEOMETRY_OMITTED). Fixture written with OCCT at run time.
add_executable(test_step_read_omitted test_step_read_omitted.cpp)
target_link_libraries(test_step_read_omitted PRIVATE worker_core)
add_test(NAME step_read_omitted COMMAND test_step_read_omitted)

# --- In-process library hardening (ADR-0016 findings, ADR-0019): every OCCT
#     lock site refuses RETRIABLE with the OCCT_GLOBALS_BUSY prefix first, and a
#     refused plan leaves no trace; the Dispatcher closes the journal window only
#     after the terminal frame is written and sizes its lane stacks as asked. ---
add_executable(test_occt_busy test_occt_busy.cpp)
target_link_libraries(test_occt_busy PRIVATE worker_core)
add_test(NAME occt_busy COMMAND test_occt_busy)
add_executable(test_dispatcher_lanes test_dispatcher_lanes.cpp)
target_link_libraries(test_dispatcher_lanes PRIVATE worker_core)
add_test(NAME dispatcher_lanes COMMAND test_dispatcher_lanes)

# --- WP-A W4.5: XCAF fidelity end to end — a colored, named multi-solid STEP
#     (authored via STEPCAFControl_Writer, see step_fixture_util.h) through the
#     probe, the xbf conversion, the `sourceCodec:"xbf"` replay op and out into the
#     MESH1 FACE_COLORS section. Generates its fixtures into the system temp dir. ---
add_executable(test_xcaf_import test_xcaf_import.cpp)
target_link_libraries(test_xcaf_import PRIVATE worker_core)
add_test(NAME xcaf_import COMMAND test_xcaf_import)

# --- DI-5 W3: the EXPORT half of the same fidelity claim — body names + per-face
#     colours out through STEPCAFControl_Writer, asserted by reading the written
#     file back through the XCAF read lane and comparing values (test_wp6_exportstep
#     covers the structural claim only). Generates its fixtures into the system
#     temp dir. ---
add_executable(test_exportstep_xcaf test_exportstep_xcaf.cpp)
target_link_libraries(test_exportstep_xcaf PRIVATE worker_core)
add_test(NAME exportstep_xcaf COMMAND test_exportstep_xcaf)

# Cross-version producer/consumer binary. CI writes under 7.9.3 and reads the
# exact artifact under 8.0.1; it is not a same-build CTest. Keep this target
# independent of worker_core so comparison-worker compile drift cannot block
# the shipping kernel's required one-way persistence gate.
add_library(occt_persistence_codec STATIC
    ../src/io/BrepCodec.cpp
    ../src/io/OcafApp.cpp
    ../src/io/XcafCodec.cpp
    ../src/util/Hashing.cpp
)
target_compile_definitions(occt_persistence_codec PUBLIC
    ONECAD_OCCT_FINGERPRINT_SEED="${ONECAD_OCCT_FINGERPRINT_SEED}"
)
target_include_directories(occt_persistence_codec PUBLIC
    ${PROJECT_SOURCE_DIR}/src
    ${OpenCASCADE_INCLUDE_DIR}
)
target_link_libraries(occt_persistence_codec PUBLIC ${OpenCASCADE_LIBRARIES})
if(OpenCASCADE_LIBRARY_DIR)
    target_link_directories(occt_persistence_codec PUBLIC ${OpenCASCADE_LIBRARY_DIR})
endif()
add_executable(test_occt_persistence test_occt_persistence.cpp)
target_link_libraries(test_occt_persistence PRIVATE occt_persistence_codec)

# --- Region-with-hole extrude: volume-checked (GProp) hole subtraction, incl. a
#     no-hole negative control (in-process, real OCCT). ---
add_executable(test_hole_extrude test_hole_extrude.cpp)
target_link_libraries(test_hole_extrude PRIVATE worker_core)
add_test(NAME hole_extrude COMMAND test_hole_extrude)

# Harness-driven ExecutePlan / session fixtures (NDJSON send/expect flows).
foreach(_fx executeplan_happy executeplan_fail_step executeplan_needsrepair
            executeplan_fencing executeplan_discard double_executeplan session_reset
            executeplan_deltas tessellate_acquire
            executeplan_region_nomatch export_mesh checkpoint_roundtrip
            executeplan_linearpattern executeplan_shell executeplan_offsetface
            executeplan_ellipse_extrude import_step)
    add_test(
        NAME harness_${_fx}
        COMMAND worker_harness
                --worker $<TARGET_FILE:onecad-worker>
                --fixture ${CMAKE_CURRENT_SOURCE_DIR}/fixtures/${_fx}.ndjson
    )
endforeach()

# --- Harness-driven fixtures against the real worker ---
# The harness (worker_harness) and the worker (onecad-worker) are declared in
# sibling directories; reference them by target name so CTest picks up the
# built binaries regardless of build layout.
add_test(
    NAME harness_hello
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${CMAKE_CURRENT_SOURCE_DIR}/fixtures/hello.ndjson
)

add_test(
    NAME harness_bad_verb
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${CMAKE_CURRENT_SOURCE_DIR}/fixtures/bad_verb.ndjson
)

# --- W-WP3b: solver-lane verb fixtures (SCHEMA §7.4) ---
# sketch_redundant / sketch_overconstrained_full / sketch_fully_constrained pin
# the OverConstrained state + "redundant" drag status (benign DOF-preserving
# redundancy) and the clean-dof-0 FullyConstrained regression.
# sketch_gesture_kinds covers the SP-2 §7.4 target kinds (entityBody / arcEnd /
# radius) + the `curves` channel; sketch_gesture stays the byte-identical
# back-compat regression for the pre-SP-2 pointId-only form.
foreach(_fx sketch_upsert sketch_gesture sketch_conflicting sketch_regions
            sketch_unknown_gesture sketch_latest_wins
            sketch_redundant sketch_overconstrained_full sketch_fully_constrained
            sketch_ellipse_upsert sketch_ellipse_regions sketch_ellipse_gesture
            sketch_gesture_kinds)
    add_test(
        NAME harness_${_fx}
        COMMAND worker_harness
                --worker $<TARGET_FILE:onecad-worker>
                --fixture ${CMAKE_CURRENT_SOURCE_DIR}/fixtures/${_fx}.ndjson
    )
endforeach()

# ---------------------------------------------------------------------------
# W-WP3c: CANONICAL cross-track fixtures. protocol/fixtures/*.ndjson are the
# Rust-authored executable form of SCHEMA.md (the same files the Rust
# ProtocolClient runs). The C++ worker MUST pass them verbatim — this is the
# interop contract. Referenced by absolute path (sibling protocol/ dir).
# ---------------------------------------------------------------------------
set(PROTOCOL_FIXTURES ${CMAKE_CURRENT_SOURCE_DIR}/../../protocol/fixtures)
add_test(NAME canonical_loft_basic COMMAND worker_harness
    --worker $<TARGET_FILE:onecad-worker>
    --fixture ${PROTOCOL_FIXTURES}/loft_basic.ndjson)
add_test(NAME canonical_loft_refusal COMMAND worker_harness
    --worker $<TARGET_FILE:onecad-worker>
    --fixture ${PROTOCOL_FIXTURES}/loft_refusal.ndjson)
add_test(NAME canonical_sweep_basic COMMAND worker_harness
    --worker $<TARGET_FILE:onecad-worker>
    --fixture ${PROTOCOL_FIXTURES}/sweep_basic.ndjson)
add_test(NAME canonical_sweep_refusal COMMAND worker_harness
    --worker $<TARGET_FILE:onecad-worker>
    --fixture ${PROTOCOL_FIXTURES}/sweep_refusal.ndjson)
add_test(
    NAME canonical_hello
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/hello.ndjson
)
add_test(
    NAME canonical_echo_error
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/echo_error.ndjson
)
# SCHEMA §7.2 `checkpointFallbackReplay` (VF-M5). The pair differs by that field
# (plus the `editedFrom` it rides with) and expects IDENTICAL frames: the field
# must be read and must not perturb a plan with nothing to gate. The behavioural
# proof lives in the Rust lane-D test — see the fixture headers.
add_test(
    NAME canonical_execute_plan_ordinary
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/execute_plan_ordinary.ndjson
)
add_test(
    NAME canonical_execute_plan_checkpoint_fallback
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/execute_plan_checkpoint_fallback.ndjson
)
# Kernel-hardening WP-H (SCHEMA §7.1/§7.2/§7.6/§7.7/§7.8): the restored-base slot
# + the fourth fence case, and the OPTIONAL reader snapshot fence. See each
# fixture header for what the sequential harness can and cannot assert (the
# "a refused export leaves no file" half is the `restored_base` ctest above).
add_test(
    NAME canonical_restore_checkpoint_base
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/restore_checkpoint_base.ndjson
)
# ONECAD-374 (SCHEMA §7.7 `retainSteps`): Rust names the checkpoints to keep.
add_test(
    NAME canonical_save_checkpoint_retain
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/save_checkpoint_retain.ndjson
)
# ONECAD-369 (SCHEMA §7.6 PreviewPlan): a full-replay edit preview leaves the
# head byte-identical and meshes only the body whose B-rep changed.
add_test(
    NAME canonical_preview_plan
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/preview_plan.ndjson
)
add_test(
    NAME canonical_reader_snapshot_fence
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/reader_snapshot_fence.ndjson
)
add_test(
    NAME canonical_bind_element_ids
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/bind_element_ids.ndjson
)
add_test(
    NAME canonical_boolean_empty_refusal
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/boolean_empty_refusal.ndjson
)
# ONECAD-362: Boolean multiple / retained tools (SCHEMA §7.3) — retention,
# consumption order and the whole-op refusals, each pinned by fixture.
add_test(
    NAME canonical_boolean_multi_tool
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/boolean_multi_tool.ndjson
)
add_test(
    NAME canonical_boolean_tools_refusal
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/boolean_tools_refusal.ndjson
)
# SCHEMA §7.2 `diagnostics[].reasonCode` (WP1-G2) — a publication refusal names
# WHICH policy branch refused it, machine-readably, while the top-level §8 code
# stays `GEOMETRY_INVALID`. See the fixture header for the recipe.
add_test(
    NAME canonical_publication_refusal
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/publication_refusal.ndjson
)
# ONECAD-30 (SCHEMA §9): a FeaturePattern producer-binding refusal — the cause and
# the instance / source record / input slot it names.
add_test(
    NAME canonical_feature_pattern_unknown_origin
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/feature_pattern_unknown_origin.ndjson
)
# SCHEMA §7.5 — every ResolveRefs resolution echoes {snapshotId, revision, refId,
# bodyId}. Rust validates that echo fail-closed; this is the worker-side half.
add_test(
    NAME canonical_resolve_refs_snapshot_echo
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/resolve_refs_snapshot_echo.ndjson
)
# SCHEMA §7.3 Pattern V2 lineage — `count-1` children named `body_<opId>:<k>`, the
# source preserved with no lifecycle event of its own. The step ANGLE is geometry
# and stays pinned in test_m6a_ops.cpp; see the fixture header.
add_test(
    NAME canonical_circular_pattern_lineage
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/circular_pattern_lineage.ndjson
)
# SCHEMA §7.3 OffsetFace `resultPolicyVersion` 2 vs 3 (WP3-C5). The PAIR is the
# contract: the same model and the same push under both readings, differing only
# in the elementMapDelta each produces. Geometry numbers (V3 1191.4159265358979 /
# V2 1405.6637061435916) are NOT pinned here — `json_subset` compares numbers
# exactly and NDJSON is the wrong instrument for a measured volume; they stay in
# test_offsetface_reblend.cpp. See each fixture header.
add_test(
    NAME canonical_offset_face_v3_reblend
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/offset_face_v3_reblend.ndjson
)
add_test(
    NAME canonical_offset_face_v2_unchanged
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/offset_face_v2_unchanged.ndjson
)
# An absolute distance against a blend-bearing closure is refused BY NAME, at
# `classify`, and the head survives it.
add_test(
    NAME canonical_offset_face_v3_refusal
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/offset_face_v3_refusal.ndjson
)
# WP5: a TILTED planar `ToFace` target crosses the wire and terminates instead of
# refusing, and the curved/uncovered/degenerate cases carry their named codes.
# This pins the TRANSITION and the diagnostic VOCABULARY, not exactness — the
# analytic volumes live in test_extrude_toface_tilted, for the same reason the
# OffsetFace pair splits contract from corpus.
add_test(
    NAME canonical_extrude_to_face_tilted
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/extrude_to_face_tilted.ndjson
)
# SCHEMA §7.6 `AnalyzeEdgeOpRange` (WP4). Pins the ECHO, the closure, the
# classification vocabulary and the refusal shape, plus the read-only guarantee
# as an identical GetWorkerHead either side of dozens of real OCCT builds. The
# measured frontier is `$any` here and pinned in test_fillet_range.cpp — the same
# contract/corpus split the OffsetFace pair uses. See the fixture header.
add_test(
    NAME canonical_analyze_edge_op_range
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/analyze_edge_op_range.ndjson
)
# SCHEMA §7.3 "Two blend classes, two budgets" + §7.2 `FILLET_BLEND_APPROXIMATED`
# (kernel-hardening WP-G). One session, one radius, two bodies: a cylinder/
# cylinder tee seam publishes WITH the warning and an analytic box edge publishes
# silent. The budget numbers are literal (they are the SCHEMA's constants); the
# OCCT measurements are `$any` and pinned in `test_fillet_acceptance_envelope`.
add_test(
    NAME canonical_fillet_approximated_blend
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/fillet_approximated_blend.ndjson
)
# SCHEMA §7.3 Fillet/Chamfer `overflow:"auto"` (2026-11-01): a native refusal on an
# over-wide blend falls back to the cliff / extended-plane overflow builder and
# warns; the same record without the field stays native-only.
add_test(
    NAME canonical_fillet_overflow
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/fillet_overflow.ndjson
)
# SCHEMA §7.3 Chamfer `angleDeg` (WP6 item 1) — and the first canonical fixture to
# drive a Chamfer at all, so it covers equal-leg and two-distance too. Pins the
# delta/bodyEvents SHAPE (a distance-angle chamfer is indistinguishable from an
# equal-leg one at the identity layer), the three named refusals, and the head
# surviving all of them. The analytic volumes live in test_wp6_ops.cpp.
add_test(
    NAME canonical_chamfer_angle_distance
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/chamfer_angle_distance.ndjson
)
# SCHEMA §7.3 `Hole.thread` (WP-T1) — cosmetic tapped hole. Pins that a threaded
# hole and its unthreaded reference produce the IDENTICAL matcher character for
# character (Option B: `params.diameter` is the drilled hole either way, and the
# worker reads nothing else from `thread`), plus the two `detail` preflight
# refusals (`HOLE_THREAD_DETAIL_UNSUPPORTED`/`_UNKNOWN`) and the head surviving
# both. The volume identity itself is measured in test_hole_op.cpp.
add_test(
    NAME canonical_hole_threaded
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/hole_threaded.ndjson
)
# SCHEMA §7.3 `Hole.points` (ONECAD-361): a V3 multi-point Hole keeps the
# single-hole planStep shape, its preflight refusals carry reasonCode +
# evidence.pointIndex without moving the head, and AcquireElementIds reports a
# hole-born element's producer slot as `descriptor.originSlot`.
add_test(
    NAME canonical_hole_points
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/hole_points.ndjson
)
# SCHEMA §7.3/§7.5/§10 Extrude generator slots: AcquireElementIds returns
# `descriptor.generatorSlot` for a V3 profile (none for legacy rect/circle), and
# ResolveRefs narrows by it only while the body still holds the producer's
# Generator claims (gate open); after a TransformBody it falls back.
add_test(
    NAME canonical_extrude_generator_slot
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/extrude_generator_slot.ndjson
)
add_test(
    NAME canonical_feature_pattern_malformed
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/feature_pattern_malformed.ndjson
)
add_test(
    NAME canonical_feature_pattern_repair
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/feature_pattern_repair.ndjson
)
# SCHEMA §7.4 `entityStates` (per-entity constrained state) — and the FIRST canonical
# fixture to drive the sketch solver lane at all. Round 1 is the load-bearing one: one
# under-constrained sketch in which the line is fully constrained and the circle is
# not, which no whole-sketch echo could produce. The two OMISSION rules (ellipse omits
# the whole map, SolveDrag never carries it) are NOT assertable here — the matcher is
# subset-only — and are pinned in test_sketch_entity_states.cpp. See the fixture header.
add_test(
    NAME canonical_sketch_entity_states
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/sketch_entity_states.ndjson
)
# SCHEMA §7.6 `ProjectToSketchPlane` (WP-P) — project picked body edges, or a
# picked face's whole boundary, into the ACTIVE sketch's plane. Self-generating:
# four bodies plus a fillet are built in-file, so the input is reproducible from
# the fixture alone. Rounds A/L are the load-bearing pair — the same face through
# BOTH this verb's `faceOutline` and `ProjectFaceBoundary` `scope:"faceOnly"`,
# asserted entity for entity and ref for ref, because two projectors answering
# "project this face's boundary" is exactly the drift no other lane catches. The
# irrational values (`minorR`, `rotation`, the arc angles) are `$any` here and
# measured in test_edge_projector.cpp; `projectedHash` is `$hex64` only.
add_test(
    NAME canonical_project_to_sketch_plane
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/project_to_sketch_plane.ndjson
)
# …and the determinism half of that contract, which no in-process test can prove:
# replay the SAME fixture's request stream twice through `--repl`, each replay
# spawning its own worker, and `cmp` the two transcripts. §7.6 claims the response
# is byte-identical across FRESH PROCESSES, so an answer that quietly depends on
# process-scoped state — a static initialised in load order, an OCCT session
# tolerance — is only visible here. No digest literal is pinned: the transcript
# carries `projectedHash` values computed from OCCT doubles and libm differs
# across macOS and Linux, so a frozen digest would gate the platform.
add_test(
    NAME canonical_project_to_sketch_plane_frames
    COMMAND ${CMAKE_CURRENT_SOURCE_DIR}/determinism/check_project_to_sketch_plane_frames.sh
            $<TARGET_FILE:worker_harness>
            $<TARGET_FILE:onecad-worker>
            ${PROTOCOL_FIXTURES}/project_to_sketch_plane.ndjson
)
# SCHEMA §7.3 `source.kind:"profile"` + §7.8 `ExtractPrismProfile` (Component
# Library WP-C). SELF-GENERATING: the fixture builds the vendor stick, bakes its
# canonical end-cap face to a temp path, and places that face back at a DIFFERENT
# length — so no binary is tracked and the input is reproducible from the file
# alone (the `import_step.ndjson` pattern). Every measured number is `$present`
# here and pinned in test_extract_prism_profile.cpp / test_component_blob_source.cpp,
# the same contract/corpus split the OffsetFace pair uses. See the fixture headers.
add_test(
    NAME canonical_place_component_profile
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/place_component_profile.ndjson
)
add_test(
    NAME canonical_extract_prism_profile_refusal
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/extract_prism_profile_refusal.ndjson
)
# …and the determinism half of that contract, which no in-process test can prove:
# replay the SAME fixture twice, each replay spawning its own worker, and `cmp`
# the two written profiles. §7.8 claims the bytes are identical across FRESH
# PROCESSES, so a frame that quietly depends on process-scoped state — a static
# initialised in load order, an OCCT session tolerance — is only visible here.
# No digest literal is pinned: libm differs across macOS and Linux, so a frozen
# SHA-256 would gate the platform instead of the determinism.
add_test(
    NAME canonical_extract_prism_profile_bytes
    COMMAND ${CMAKE_CURRENT_SOURCE_DIR}/determinism/check_prism_profile_bytes.sh
            $<TARGET_FILE:worker_harness>
            $<TARGET_FILE:onecad-worker>
            ${PROTOCOL_FIXTURES}/place_component_profile.ndjson
            /tmp/onecad_canonical_profile.brep
)

# W-WP3c: interop smoke — replay the Rust-authored contract via the harness (no
# Rust compiled here; live Rust<->C++ interop is W-WP4/R-WP11). See the script
# header for the boundary rationale.
add_test(
    NAME interop_smoke
    COMMAND ${CMAKE_CURRENT_SOURCE_DIR}/interop/check_interop.sh
            $<TARGET_FILE:worker_harness>
            $<TARGET_FILE:onecad-worker>
            ${PROTOCOL_FIXTURES}
)

# ONECAD-242: the harness must fail a wrong envelope field, a wrong residual, an
# array of another length and an unknown directive.
add_test(
    NAME harness_matcher_controls
    COMMAND ${CMAKE_CURRENT_SOURCE_DIR}/interop/check_matcher_controls.sh
            $<TARGET_FILE:worker_harness>
            $<TARGET_FILE:onecad-worker>
            ${PROTOCOL_FIXTURES}
)

# ---------------------------------------------------------------------------
# W-WP2 ported kernel prototypes (assert-style standalone mains).
# All link worker_core (kernel port + OCCT + vendored planegcs) and inherit
# its PUBLIC include dirs (src, src/kernel, third_party, OCCT).
# ---------------------------------------------------------------------------
set(WP2_PROTOTYPES
    proto_elementmap_rigorous     # THE parity gate (ElementMap descriptor/hash)
    proto_custom_map              # ElementMap history update / ID preservation
    proto_tnaming                 # OCAF TNaming reference (OCCT-only)
    proto_planegcs_integration    # vendored PlaneGCS solve smoke
)
foreach(_proto ${WP2_PROTOTYPES})
    add_executable(${_proto} prototypes/${_proto}.cpp)
    target_link_libraries(${_proto} PRIVATE worker_core)
    # Keep assert() live regardless of build type. CI/default is Release
    # (-DNDEBUG), which would otherwise turn the assert-based prototypes into
    # unconditional passes. Target COMPILE_OPTIONS are emitted after
    # CMAKE_CXX_FLAGS_<CONFIG>, so -UNDEBUG wins (mirrors OneCAD-CPP tests).
    target_compile_options(${_proto} PRIVATE -UNDEBUG)
    add_test(NAME ${_proto} COMMAND ${_proto})
endforeach()

# --- ID-parity gate: diff proto_elementmap_rigorous stdout against the frozen
#     OneCAD-CPP corpus recording (proves descriptor/hash/ID parity). ---
add_test(
    NAME parity_elementmap_rigorous
    COMMAND ${CMAKE_CURRENT_SOURCE_DIR}/parity/check_parity.sh
            $<TARGET_FILE:proto_elementmap_rigorous>
            ${CMAKE_CURRENT_SOURCE_DIR}/../../corpus/expected-values/proto_elementmap_rigorous.txt
)

# ---------------------------------------------------------------------------
# W-WP3a sketch-stack prototypes (Qt-stripped ports of OneCAD-CPP sketch tests).
# All link worker_core (now including the Qt-free sketch entity stack + loop +
# vendored planegcs) and keep asserts live via -UNDEBUG.
# ---------------------------------------------------------------------------
set(WP3_PROTOTYPES
    proto_loop_detector                  # region detection from closed sketch loops
    proto_face_builder                   # OCCT wire/face build from detected loops
    proto_sketch_geometry                # entity geometry math
    proto_sketch_constraints             # constraint satisfaction (JSON test stripped)
    proto_sketch_solver                  # PlaneGCS solve + drag semantics
    proto_sketch_fixed_and_move          # Fixed constraint + plane translation
    proto_sketch_constraint_applicability  # selection→applicable-constraint rules
)
foreach(_proto ${WP3_PROTOTYPES})
    add_executable(${_proto} prototypes/${_proto}.cpp)
    target_link_libraries(${_proto} PRIVATE worker_core)
    target_compile_options(${_proto} PRIVATE -UNDEBUG)  # keep assert() live (Release)
    add_test(NAME ${_proto} COMMAND ${_proto})
endforeach()

# --- Parity gates (terminator + exit code vs frozen OneCAD-CPP corpus).
#     Full byte-parity is impossible: the recordings contain Qt category logging
#     with random per-run UUIDs (non-reproducible even by the oracle). See
#     parity/check_terminator.sh for the rationale; the gate proves the ported
#     binary passes the same in-source asserts and reaches the same terminal
#     state as the oracle. ---
add_test(
    NAME parity_loop_detector
    COMMAND ${CMAKE_CURRENT_SOURCE_DIR}/parity/check_terminator.sh
            $<TARGET_FILE:proto_loop_detector>
            ${CMAKE_CURRENT_SOURCE_DIR}/../../corpus/expected-values/proto_loop_detector.txt
)
add_test(
    NAME parity_sketch_solver
    COMMAND ${CMAKE_CURRENT_SOURCE_DIR}/parity/check_terminator.sh
            $<TARGET_FILE:proto_sketch_solver>
            ${CMAKE_CURRENT_SOURCE_DIR}/../../corpus/expected-values/proto_sketch_solver.txt
)
# NOTE: proto_face_builder has NO corpus recording in corpus/expected-values/,
# so it is gated exit-0 only (the add_test above); its asserts are the oracle.

# --- GEAR-GENERATOR G1: the gear SOLID builder (OCCT). Validity, solid count,
#     volume bounds against root/addendum cylinders, determinism, bore
#     arithmetic, placement, and the refusal matrix. ---
add_executable(test_gear_tool test_gear_tool.cpp)
target_link_libraries(test_gear_tool PRIVATE worker_core)
add_test(NAME gear_tool COMMAND test_gear_tool)

# --- GEAR-GENERATOR G1: the `Gear` OPERATION (SCHEMA §7.3) — D1 mint lineage,
#     both placement modes, the 1e-3 mm placement fence, determinism, and the
#     refusal matrix including the UNSUPPORTED helical path. ---
add_executable(test_gear_op test_gear_op.cpp)
target_link_libraries(test_gear_op PRIVATE worker_core)
add_test(NAME gear_op COMMAND test_gear_op)

add_executable(test_extrude_boolean_modes test_extrude_boolean_modes.cpp)
target_link_libraries(test_extrude_boolean_modes PRIVATE worker_core)
add_test(NAME extrude_boolean_modes COMMAND test_extrude_boolean_modes)
# Kernel-hardening WP-C — an Extrude `Add` whose tool never touches the target is a
# NAMED refusal (`EXTRUDE_ADD_DISJOINT`) with the target intact, never a split.
add_test(
    NAME canonical_extrude_add_disjoint_refusal
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/extrude_add_disjoint_refusal.ndjson
)
# Kernel-hardening WP-E — a revolve profile that CROSSES its axis is refused by name
# (`REVOLVE_PROFILE_CROSSES_AXIS`) before any kernel work; cross-track pin.
add_test(
    NAME canonical_revolve_profile_crosses_axis
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/revolve_profile_crosses_axis.ndjson
)
# Kernel-hardening WP-B — an optional `regionAnchor` rebinds a profile whose stored
# V3 `regionId` a dimensional edit re-minted; cross-track pin of the §7.2 warning
# `REGION_REBOUND_BY_ANCHOR` and of the two literal cell ids.
add_test(
    NAME canonical_region_anchor_rebind
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/region_anchor_rebind.ndjson
)
# Kernel-hardening WP-F — a Chamfer's reference face is a PERSISTED typed ref
# (`referenceFaces` pairs, face refs in the trailing inputs[] slots): the §7.6
# `PrepareEdgeOp` contour + adjacency handshake, a typed pair accepted and still
# resolving across an ordinal-permuting upstream hole, the NOT_ADJACENT refusal by
# name with the head untouched, and an uncovered contour halting `needsRepair`.
add_test(
    NAME canonical_chamfer_reference_face
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/chamfer_reference_face.ndjson
)
# Kernel-hardening WP-F — LEGACY asymmetric chamfer records (no pair) halt
# `needsRepair` with the op-built §9 reason `legacyReferenceFace` + `seedEdgeId` +
# the two adjacent faces tied, in EVERY lane (no `editedFrom`, `editedFrom` 1,
# `editedFrom` 2, and the `angleDeg` form); an equal-leg record is untouched.
add_test(
    NAME canonical_chamfer_reference_face_legacy_needsrepair
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/chamfer_reference_face_legacy_needsrepair.ndjson
)
# Kernel-hardening WP-I — a mated component RE-SEATS on the resolved geometry: a
# coincident seat PROJECTED onto the resolved plane (a 5 -> 8 mm plate carries its
# screw, `matePlacement` z +3 exactly), the op-built §9 `mateAxisReversed` halt
# with its two labelled same-face candidates plus `resolvedAxis`/`frozenAxis`/
# `resolvedSidedness` and the §7.2 `mateResolved` echo beside it, and the
# `mateSeatOffFace` halt with the nearest point of the face as its candidate. The
# GEOMETRIC reversal (the same hole rebuilt from the other end) is pinned in
# test_component_mate_reseat.cpp; this file pins the wire contract.
add_test(
    NAME canonical_place_component_mate_reseat
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/place_component_mate_reseat.ndjson
)
# Component Library — the worker ENFORCES the generator version pin (UNSUPPORTED for a
# version it does not implement or an absent one), `embedded` places a baked BRep
# (self-generating via ExportGeometry), and DetachComponent keeps the body.
# `preview_component_mate_placement`: PreviewOp echoes the mate-resolved placement.
foreach(_fx place_component_generator_version_refusal place_component_iso4032
        place_component_iso7089 place_component_embedded detach_component
        preview_component_mate_placement)
    add_test(
        NAME canonical_${_fx}
        COMMAND worker_harness
                --worker $<TARGET_FILE:onecad-worker>
                --fixture ${PROTOCOL_FIXTURES}/${_fx}.ndjson
    )
endforeach()
# Kernel-hardening WP-I — §7.3 gear referenceability ENFORCED: `AcquireElementIds`
# unchanged (it mints nothing), `BindElementIds` on a tooth flank refused by name
# with `REF_UNRESOLVED` + `bindingIndex` + the `GEAR_FACE_NOT_REFERENCEABLE`
# diagnostic, nothing minted and the head identical field for field either side;
# the axle bore and an end cap are the positive controls and still bind.
add_test(
    NAME canonical_gear_face_refusal
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/gear_face_refusal.ndjson
)
# Kernel-hardening WP-B — §7.4 `maxResidual`, REPORTING ONLY. Rounds 1 and 2 are the
# load-bearing pair (0.0 on a well-conditioned dimensioned rectangle, non-zero on the
# contradictory Distance 10/20 pair), rounds 3 and 4 carry the field onto BOTH
# `EndGesture` branches. Every round also pins the verdict PlaneGCS reported, so a
# measurement that ever moved a decision fails here. No non-zero residual literal is
# pinned and the SolveDrag/BeginGesture ABSENCES are not assertable by a subset
# matcher — both live in test_solver_residual.cpp. See the fixture header.
# Kernel-hardening WP-S1 — §7.4 `SketchRegions` diagnostics. Leg 1 pins the refusal
# carrying `reasonCode` + WIRE `entityIds` in normative source order on an UNCHANGED
# `OP_FAILED` envelope (a new top-level code would fail the frame and cost every
# in-flight request); leg 2 pins the advisory channel, where a degenerate entity is
# dropped and the region still publishes. `message` is deliberately unpinned — it is
# prose; `reasonCode` is what a consumer routes on. See the fixture header.
add_test(
    NAME canonical_sketch_regions_diagnostics
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/sketch_regions_diagnostics.ndjson
)
add_test(
    NAME canonical_sketch_solve_residual
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/sketch_solve_residual.ndjson
)
add_test(
    NAME canonical_sketch_upsert_writeback
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/sketch_upsert_writeback.ndjson
)
add_test(
    NAME canonical_sketch_exact_truth
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/sketch_exact_truth.ndjson
)
# Kernel-hardening WP-A — ResolveRefs all-three-outcome coverage, moved from the
# harness lane so the §9 `scoringVersion` (6) is pinned in BOTH lanes (§13).
add_test(
    NAME canonical_resolve_refs
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/resolve_refs.ndjson
)
# ONECAD-537 — §7.5 ResolveRefs OPTIONAL `editContext`: absent is unchanged,
# `postUpstreamEdit: true` applies the §10 descriptor-tie veto to a congruent twin,
# malformed is PROTOCOL_ERROR. Also replayed from Rust (reference_lifecycle.rs).
add_test(
    NAME canonical_resolve_refs_edit_context
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/resolve_refs_edit_context.ndjson
)
# UX-2026-09-14 WP-1 (B1) — the WIRE CONTRACT of sketch host-face tracking:
# §7.2 `planStep.sketchPlacement` + the `SKETCH_HOST_RESEATED` info diagnostic on a
# host that moved, a §9 item at `<opId>.input0` with the plan halted at m−1 when the
# host is gone, the op-built `sketchHostNonPlanar` on a cylindrical host, and the
# `CUT_NO_EFFECT` refusal riding `perStepResults` (a failed step emits no planStep).
# The NUMBERS are `test_sketch_host_reseat.cpp`. See the fixture header.
add_test(
    NAME canonical_sketch_host_face_reseat
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/sketch_host_face_reseat.ndjson
)

# Kernel-hardening WP-E — commit-tier validation: a revolve profile crossing its axis
# refuses by name; touching the axis is legal (degenerate pole edges).
add_executable(test_commit_tier_validation test_commit_tier_validation.cpp)
target_link_libraries(test_commit_tier_validation PRIVATE worker_core)
add_test(NAME commit_tier_validation COMMAND test_commit_tier_validation)

# Review NEW-03 — a finite direction whose squared norm overflows ([1e200,0,0])
# normalizes exactly: LinearPattern/CircularPattern/MirrorBody/TransformBody/
# FeaturePattern/Gear frame results match the unit-direction control.
add_executable(test_direction_scale test_direction_scale.cpp)
target_link_libraries(test_direction_scale PRIVATE worker_core)
add_test(NAME direction_scale COMMAND test_direction_scale)

# Review NEW-01 — gear referenceability follows the EVALUATED body frame: a cap of a
# gear rotated by TransformBody (same plan, incremental plan, face-placed gear)
# binds; a tooth flank stays refused (GEAR_FACE_NOT_REFERENCEABLE).
add_executable(test_gear_transformed_referenceability test_gear_transformed_referenceability.cpp)
target_link_libraries(test_gear_transformed_referenceability PRIVATE worker_core)
add_test(NAME gear_transformed_referenceability COMMAND test_gear_transformed_referenceability)

# Kernel audit 2026-11-11 finding 1 — near-axis revolve: a signed gap sweep that
# used to SIGSEGV at ±1e-7 mm now refuses by name (REVOLVE_PROFILE_NEAR_AXIS /
# REVOLVE_PROFILE_CROSSES_AXIS); on-axis and ≥ resolution profiles keep their volumes.
add_executable(test_revolve_near_axis test_revolve_near_axis.cpp)
target_link_libraries(test_revolve_near_axis PRIVATE worker_core)
add_test(NAME revolve_near_axis COMMAND test_revolve_near_axis)

# UX-2026-09-14 WP-1 (B1) — the NUMBERS from `docs/design/astra/
# sketch-host-face-transport.md` §6: frame transport G1/G2/G4/G8/G9, the τGS
# conditioning boundary, an invalid stored basis, the significance thresholds, the
# anchor-not-origin seat witness, and the Cut-effect vectors G10/G11/G12. The wire
# contract is `canonical_sketch_host_face_reseat` below.
add_executable(test_sketch_host_reseat test_sketch_host_reseat.cpp)
target_link_libraries(test_sketch_host_reseat PRIVATE worker_core)
add_test(NAME sketch_host_reseat COMMAND test_sketch_host_reseat)

# Kernel-hardening WP-B — `regionAnchor` rebinds a profile whose stored V3 `regionId`
# was re-minted by a dimensional edit; an anchor outside every cell keeps the refusal.
add_executable(test_region_anchor test_region_anchor.cpp)
target_link_libraries(test_region_anchor PRIVATE worker_core)
add_test(NAME region_anchor COMMAND test_region_anchor)

# WP-B probes — region identity/detection robustness and honest solve reporting.
# Nesting under a large-radius arc, and a 100-line profile against the
# exact-refinement curve-pair ceiling.
add_executable(test_region_containment test_region_containment.cpp)
target_link_libraries(test_region_containment PRIVATE worker_core)
add_test(NAME region_containment COMMAND test_region_containment)

# A solve that converges to a local minimum of an unsatisfiable system must not
# report success (ConstraintSolver.cpp `Success || Converged`) — and, since T4.4,
# the §7.4 `maxResidual` numbers and absences the canonical fixture cannot pin:
# the measured 10 mm / ~0, the +infinity skip, that `EndGesture` measures on its
# `commit.finalTarget` branch too, and that `SolveDrag`/`BeginGesture` never do.
add_executable(test_solver_residual test_solver_residual.cpp)
add_executable(test_exact_truth test_exact_truth.cpp)
target_link_libraries(test_exact_truth PRIVATE worker_core)
target_compile_options(test_exact_truth PRIVATE -UNDEBUG)
add_test(NAME exact_truth COMMAND test_exact_truth)
target_link_libraries(test_solver_residual PRIVATE worker_core)
add_test(NAME solver_residual COMMAND test_solver_residual)

# A drag step computes no diagnosis nobody reads, and a late reader sees exactly
# what the eager order produced.
add_executable(test_solver_lazy_diagnosis test_solver_lazy_diagnosis.cpp)
target_link_libraries(test_solver_lazy_diagnosis PRIVATE worker_core)
add_test(NAME solver_lazy_diagnosis COMMAND test_solver_lazy_diagnosis)

add_executable(test_sketch_upsert_writeback test_sketch_upsert_writeback.cpp)
target_link_libraries(test_sketch_upsert_writeback PRIVATE worker_core)
add_test(NAME sketch_upsert_writeback COMMAND test_sketch_upsert_writeback)

# WP-F probe — an ASYMMETRIC chamfer must keep its long leg on the same PHYSICAL
# face across an upstream edit. `reference_face` picks the adjacent face with the
# smaller snapshot-scoped face ordinal, so a feature that reorders the face map
# mirrors the two legs; volume, mass and face count are all blind to the swap, so
# the chamfer face's own bounding box is the signature.
add_executable(test_chamfer_reference_face test_chamfer_reference_face.cpp)
target_link_libraries(test_chamfer_reference_face PRIVATE worker_core)
add_test(NAME chamfer_reference_face COMMAND test_chamfer_reference_face)

add_executable(test_exact_consumers test_exact_consumers.cpp)
target_link_libraries(test_exact_consumers PRIVATE worker_core)
target_compile_options(test_exact_consumers PRIVATE -UNDEBUG)
add_test(NAME exact_consumers COMMAND test_exact_consumers)

add_executable(test_point_drag_truth test_point_drag_truth.cpp)
target_link_libraries(test_point_drag_truth PRIVATE worker_core)
target_compile_options(test_point_drag_truth PRIVATE -UNDEBUG)
add_test(NAME point_drag_truth COMMAND test_point_drag_truth)

add_test(NAME canonical_sketch_point_drag_truth COMMAND worker_harness
    --worker $<TARGET_FILE:onecad-worker>
    --fixture ${PROTOCOL_FIXTURES}/sketch_point_drag_truth.ndjson)

add_test(
    NAME canonical_sketch_center_refs
    COMMAND worker_harness
            --worker $<TARGET_FILE:onecad-worker>
            --fixture ${PROTOCOL_FIXTURES}/sketch_center_refs.ndjson
)

add_executable(test_tangent_at_point test_tangent_at_point.cpp)
target_link_libraries(test_tangent_at_point PRIVATE worker_core)
add_test(NAME tangent_at_point COMMAND test_tangent_at_point)

add_test(NAME canonical_sketch_tangent_endpoint COMMAND worker_harness
    --worker $<TARGET_FILE:onecad-worker>
    --fixture ${PROTOCOL_FIXTURES}/sketch_tangent_endpoint.ndjson)

# Overflow fillet/chamfer on one isolated straight convex edge (blend larger than
# one adjacent face): analytic padded tool + Cut, certified. Kernel only.
add_executable(test_blend_overflow test_blend_overflow.cpp)
target_link_libraries(test_blend_overflow PRIVATE worker_core)
add_test(NAME blend_overflow COMMAND test_blend_overflow)

add_executable(test_source_capture test_source_capture.cpp)
target_link_libraries(test_source_capture PRIVATE worker_core)
target_compile_definitions(test_source_capture PRIVATE ONECAD_REPO_ROOT="${CMAKE_SOURCE_DIR}/..")
add_test(NAME source_capture COMMAND test_source_capture)

add_executable(test_harness_artifacts test_harness_artifacts.cpp)
target_link_libraries(test_harness_artifacts PRIVATE worker_core)
add_test(NAME harness_artifacts COMMAND test_harness_artifacts)

add_executable(test_source_claim_budget test_source_claim_budget.cpp)
target_include_directories(test_source_claim_budget PRIVATE ${CMAKE_CURRENT_SOURCE_DIR}/../src)
add_test(NAME source_claim_budget COMMAND test_source_claim_budget)

add_executable(test_source_ledger test_source_ledger.cpp)
target_link_libraries(test_source_ledger PRIVATE worker_core)
add_test(NAME source_ledger COMMAND test_source_ledger)

add_executable(test_source_budget_scale test_source_budget_scale.cpp)
target_link_libraries(test_source_budget_scale PRIVATE worker_core)
add_test(NAME source_budget_scale COMMAND test_source_budget_scale)

add_executable(test_sweep test_sweep.cpp)
target_link_libraries(test_sweep PRIVATE worker_core)
add_test(NAME sweep COMMAND test_sweep)

add_executable(test_union_internals test_union_internals.cpp)
target_link_libraries(test_union_internals PRIVATE worker_core)
add_test(NAME union_internals COMMAND test_union_internals)

# Kernel audit 2026-11-11 #10: a legacy profile's chord approximation is reported.
add_executable(test_legacy_profile_polygonized test_legacy_profile_polygonized.cpp)
target_link_libraries(test_legacy_profile_polygonized PRIVATE worker_core)
add_test(NAME legacy_profile_polygonized COMMAND test_legacy_profile_polygonized)
