cmake_minimum_required(VERSION 3.25)
project(onecad-worker VERSION 0.1.0 LANGUAGES CXX)

set(ONECAD_OCCT_ROOT "" CACHE PATH "Root of caller-selected OCCT installation")
set(ONECAD_OCCT_VERSION "8.0.1" CACHE STRING "Exact OCCT version required by this worker build")
set(ONECAD_OCCT_BUILD_ID "local" CACHE STRING "Stable identity of the OCCT build artifact")
set(ONECAD_WORKER_BUILD_DIR "${CMAKE_BINARY_DIR}" CACHE PATH "Expected worker binary directory")
# The embedded (in-process) kernel build: scripts/build-ios-worker.sh. iOS has
# no sidecar and no host to run the tests on, so it is library-only by force.
option(ONECAD_WORKER_LIBRARY_ONLY
    "Configure only onecad_worker_lib + its link probe (no sidecar, tests or tools)" OFF)
option(ONECAD_WORKER_LIB_TEST_HOOKS
    "Compile Debug.Busy and the __slow op hook into onecad_worker_lib (never for release apps)" OFF)
if(CMAKE_SYSTEM_NAME STREQUAL "iOS")
    set(ONECAD_WORKER_LIBRARY_ONLY ON CACHE BOOL "" FORCE)
endif()

file(REAL_PATH "${CMAKE_BINARY_DIR}" _onecad_actual_build_dir)
file(REAL_PATH "${ONECAD_WORKER_BUILD_DIR}" _onecad_requested_build_dir BASE_DIRECTORY "${CMAKE_SOURCE_DIR}")
if(NOT _onecad_actual_build_dir STREQUAL _onecad_requested_build_dir)
    message(FATAL_ERROR
        "ONECAD_WORKER_BUILD_DIR (${_onecad_requested_build_dir}) must match the active CMake binary directory (${_onecad_actual_build_dir})")
endif()

# --- Language standard ---
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

# Export compile_commands.json for tooling (clangd, etc.)
set(CMAKE_EXPORT_COMPILE_COMMANDS ON)

# --- Dependency discovery (OCCT / Eigen3 / Boost) ---
include(${CMAKE_CURRENT_SOURCE_DIR}/cmake/Dependencies.cmake)

# --- RPATH follows the resolved OCCT artifact; no machine-local prefix. ---
set(CMAKE_BUILD_RPATH "${OpenCASCADE_LIBRARY_DIR};@executable_path/../Frameworks")
set(CMAKE_INSTALL_RPATH "${OpenCASCADE_LIBRARY_DIR};@executable_path/../Frameworks")
set(CMAKE_MACOSX_RPATH ON)
if(NOT APPLE)
    # GNU ld defaults to --enable-new-dtags, which emits DT_RUNPATH instead of
    # DT_RPATH. DT_RUNPATH is NOT transitive: it resolves only the binary's own
    # DT_NEEDED entries, so OCCT's inter-library edges (libTKOffset -> libTKG2d,
    # 26 of them) fall through to the system search path and the worker dies at
    # startup with "cannot open shared object file". OCCT's own libraries carry
    # no RPATH/RUNPATH, so nothing downstream can recover it. DT_RPATH IS
    # transitive, which is what makes the single OCCT lib dir above sufficient —
    # the behaviour macOS already gets from LC_RPATH.
    add_link_options(-Wl,--disable-new-dtags)
endif()

set(ONECAD_OCCT_SOURCE_COMMIT "unknown")
set(ONECAD_OCCT_NORMALIZED_BUILD_OPTIONS
    "type=${OpenCASCADE_BUILD_TYPE},shared=${OpenCASCADE_BUILD_SHARED_LIBS},tbb=${OpenCASCADE_WITH_TBB},freetype=${OpenCASCADE_WITH_FREETYPE},freeimage=${OpenCASCADE_WITH_FREEIMAGE},vtk=${OpenCASCADE_WITH_VTK},ffmpeg=${OpenCASCADE_WITH_FFMPEG},gles2=${OpenCASCADE_WITH_GLES2}")
if(ONECAD_OCCT_ROOT AND EXISTS "${ONECAD_OCCT_ROOT}/share/onecad/occt-build.cmake")
    include("${ONECAD_OCCT_ROOT}/share/onecad/occt-build.cmake")
    if(ONECAD_OCCT_SOURCE_COMMIT STREQUAL "unknown" OR
       NOT DEFINED ONECAD_OCCT_BUILT_ID OR ONECAD_OCCT_BUILT_ID STREQUAL "" OR
       ONECAD_OCCT_NORMALIZED_BUILD_OPTIONS STREQUAL "")
        message(FATAL_ERROR
            "OCCT artifact metadata is incomplete; rebuild it with scripts/build-pinned-occt.sh")
    endif()
    if(DEFINED ONECAD_OCCT_BUILT_ID)
        if(ONECAD_OCCT_BUILD_ID STREQUAL "local")
            set(ONECAD_OCCT_BUILD_ID "${ONECAD_OCCT_BUILT_ID}")
        elseif(NOT ONECAD_OCCT_BUILD_ID STREQUAL ONECAD_OCCT_BUILT_ID)
            message(FATAL_ERROR
                "ONECAD_OCCT_BUILD_ID (${ONECAD_OCCT_BUILD_ID}) does not match artifact metadata (${ONECAD_OCCT_BUILT_ID})")
        endif()
    endif()
elseif(ONECAD_OCCT_BUILD_ID STREQUAL "local" OR ONECAD_OCCT_BUILD_ID STREQUAL "")
    message(FATAL_ERROR
        "OCCT artifact metadata is absent; set a unique ONECAD_OCCT_BUILD_ID or use scripts/build-pinned-occt.sh")
else()
    # External exact roots remain usable for development, but never share the
    # default provenance token with another binary-compatible build.
    set(ONECAD_OCCT_SOURCE_COMMIT "external:${ONECAD_OCCT_BUILD_ID}")
endif()
set(ONECAD_KERNEL_POLICY_VERSION "1")
set(ONECAD_OCCT_FINGERPRINT_SEED
    "occtVersion=${OpenCASCADE_VERSION}|sourceCommit=${ONECAD_OCCT_SOURCE_COMMIT}|buildOptions=${ONECAD_OCCT_NORMALIZED_BUILD_OPTIONS}|buildId=${ONECAD_OCCT_BUILD_ID}|kernelPolicyVersion=${ONECAD_KERNEL_POLICY_VERSION}")

# ---------------------------------------------------------------------------
# Vendored PlaneGCS (FreeCAD Sketcher solver) — added BEFORE the first-party
# -Wall -Wextra so PlaneGCS builds quietly, mirroring OneCAD-CPP's root
# CMakeLists (add_subdirectory(third_party/planegcs) precedes its warning
# flags). Directory-scoped add_compile_options only affects targets declared
# after it, so PlaneGCS's own sources never see -Wall -Wextra.
# ---------------------------------------------------------------------------
add_subdirectory(third_party/planegcs)

# Mark PlaneGCS's public headers as SYSTEM for every consumer so warnings from
# GCS.h/Geo.h/Constraints.h do not leak into first-party TUs compiled with
# -Wall -Wextra. Done here (not in the vendored CMakeLists, which is copied
# wholesale) to keep the vendor tree byte-identical to OneCAD-CPP.
get_target_property(_planegcs_inc planegcs INTERFACE_INCLUDE_DIRECTORIES)
if(_planegcs_inc)
    set_target_properties(planegcs PROPERTIES
        INTERFACE_SYSTEM_INCLUDE_DIRECTORIES "${_planegcs_inc}")
endif()

# --- Warnings: first-party code only. No -Werror (per project convention). ---
add_compile_options(-Wall -Wextra)

# ---------------------------------------------------------------------------
# worker_core : STATIC library — everything except main.cpp
# ---------------------------------------------------------------------------
add_library(worker_core STATIC
    src/protocol/Frame.cpp
    src/protocol/Envelope.cpp
    src/protocol/Dispatcher.cpp
    # --- W-WP3b: sketch solver lane (SCHEMA §7.4 verbs) ---
    src/protocol/SolverLane.cpp
    # --- W-WP4: session + transactional ExecutePlan (SCHEMA §7.1/§7.2) ---
    src/util/Hashing.cpp
    src/session/Session.cpp
    src/session/ScratchJob.cpp
    src/session/ShapeMetrics.cpp
    src/session/BodyMetrics.cpp
    src/session/PrivateShapes.cpp
    src/session/Signatures.cpp
    src/session/RetainedMeshes.cpp
    src/session/PlanExecutor.cpp
    src/session/SketchHostReseat.cpp
    src/session/FeaturePattern.cpp
    src/session/FeaturePatternIdentity.cpp
    src/session/FeaturePatternValidation.cpp
    src/session/PreviewOp.cpp
    # --- ONECAD-369: full-replay edit preview (SCHEMA §7.6 PreviewPlan) ---
    src/session/PreviewMesh.cpp
    src/session/PreviewPlan.cpp
    src/session/EditOperandContext.cpp
    src/session/Tessellate.cpp
    # --- W-WP5: REAL OCCT ops + ElementMap V2 + tessellation ---
    src/elementmap/ElementMapPartition.cpp
    # --- WP3 C3: one history over a multi-stage chain (OffsetFace DirectModeler) ---
    src/elementmap/ComposedHistory.cpp
    # --- W-WP6: resolution ladder (scoring / min-cost assignment / orchestration) ---
    src/elementmap/Scoring.cpp
    src/elementmap/Assignment.cpp
    src/elementmap/Ladder.cpp
    src/kernel/diagnostics/OperationDiagnostic.cpp
    src/kernel/validation/GeometryPrecision.cpp
    src/kernel/validation/ShapeAudit.cpp
    src/kernel/validation/ShapeMemo.cpp
    src/kernel/validation/ShapeState.cpp
    src/kernel/fillet/FilletAnalyzer.cpp
    src/kernel/fillet/FilletBuilder.cpp
    src/kernel/fillet/EdgeContour.cpp
    src/kernel/fillet/FilletSemanticChecks.cpp
    src/kernel/fillet/BlendEvidence.cpp
    src/kernel/fillet/BlendRecognizer.cpp
    src/kernel/fillet/AnalyticBlend.cpp
    src/kernel/fillet/BlendOverflow.cpp
    src/kernel/fillet/BlendOverflowPlan.cpp
    # --- WP3 C4: the suppress -> reblend engine (not wired to any op) ---
    src/kernel/fillet/BlendReconstruction.cpp
    # --- WP4 kernel half: feasible radius/distance range, bracketed by REAL
    #     builds. Verb-independent; no op and no protocol consume it yet. ---
    src/kernel/fillet/FilletRangeAnalyzer.cpp
    src/ops/OpCommon.cpp
    src/ops/ExtrudeOp.cpp
    src/ops/TopologyHistory.cpp
    src/ops/GeneratorSlots.cpp
    src/ops/BooleanOp.cpp
    src/ops/BooleanInternals.cpp
    src/ops/BooleanParticipation.cpp
    # --- W-WP6: new OCCT ops (Revolve / Fillet / Chamfer) + STEP IO ---
    src/ops/RevolveOp.cpp
    src/ops/RevolveProfileAxis.cpp
    src/ops/LoftOp.cpp
    src/ops/SweepOp.cpp
    src/ops/FilletChamferOp.cpp
    src/ops/EdgeOpOverflow.cpp
    # --- M6a: breadth ops (Shell / Linear+Circular pattern / MirrorBody) ---
    src/ops/ShellOp.cpp
    # --- OFFSET-FACE W1: direct-modeling per-face offset (`op.offsetFace`, §7.3)
    #     + its read-only authoring handshake (`PrepareOffsetFace`, §7.6). ---
    src/ops/OffsetFaceOp.cpp
    # --- WP3-C5: the `resultPolicyVersion: 3` blend-aware closure walk. ---
    src/ops/OffsetFaceBlend.cpp
    src/session/PrepareOffsetFace.cpp
    src/session/ExtractPrismProfile.cpp
    src/session/EdgePicks.cpp
    src/session/PrepareEdgeOp.cpp
    # --- WP4: the read-only feasible-range query behind the edge-op guard
    #     (`AnalyzeEdgeOpRange`, SCHEMA §7.6). ---
    src/session/AnalyzeEdgeOpRange.cpp
    src/ops/PatternOp.cpp
    src/ops/MirrorOp.cpp
    # --- WP-B W0: rigid multi-target placement (`TransformBody`, SCHEMA §7.3) ---
    src/ops/TransformOp.cpp
    # --- WP-C T3: machined hole (simple / counterbore / countersink, SCHEMA §7.3) ---
    src/ops/HoleTool.cpp
    src/ops/HoleOp.cpp
    src/ops/HolePoints.cpp
    # --- COMPONENT-LIBRARY WP-0.2: placed-component op family (`PlaceComponent`,
    #     SCHEMA §7.3) ---
    src/ops/ComponentOp.cpp
    # --- COMPONENT-LIBRARY WP-A1: per-family generator dispatch + dimension tables
    #     (spec §6) ---
    src/ops/ComponentGenerators.cpp
    src/ops/FastenerTables.cpp
    # --- COMPONENT-LIBRARY P3 WP-3.1: mate re-seat candidate-transform math ---
    src/ops/ComponentMateSolver.cpp
    src/io/ExportStep.cpp
    # --- COMPONENT-LIBRARY WP-3.2: body → §7.3 replay-codec bytes (`ExportGeometry`,
    #     SCHEMA §7.8) — what an `embedded` / `document` component source is baked
    #     from. ---
    src/io/ExportGeometry.cpp
    src/io/MeshExport.cpp
    src/io/Checkpoint.cpp
    # --- STEP-IMPORT WP-A W0: pure STEP read core + OCCT global-state guards. ---
    src/io/OcctStaticGuard.cpp
    src/io/StepRead.cpp
    # --- STEP-IMPORT WP-A W1: the `ImportStep` op (§7.3) + the read-only
    #     `InspectStep` verb (§7.8) + the BinTools brep byte form they share. ---
    src/io/BrepCodec.cpp
    # --- WP-A W4.5: XCAF fidelity — the BinXCAF (`.xbf`) replay codec that keeps
    #     product names + face colors across save/reopen, and the attribute-only
    #     STEP pass that harvests them. OCCT's XCAF/OCAF libs (TKXCAF, TKLCAF,
    #     TKBinXCAF, TKCDF, TKVCAF) already ride in ${OpenCASCADE_LIBRARIES}. ---
    src/io/OcafApp.cpp
    src/io/XcafCodec.cpp
    src/io/XcafRead.cpp
    src/io/InspectStep.cpp
    src/ops/ImportOp.cpp
    src/session/ElementIdentity.cpp
    # --- WP-C1: read-only exact mass properties (SCHEMA §7.5) ---
    src/session/MassProperties.cpp
    src/session/BodyTopology.cpp
    src/tess/Mesh1.cpp
    src/tess/MeshHandle.cpp
    src/tess/SurfaceNormals.cpp
    src/tess/Tessellate.cpp
    src/sketch/WireSketch.cpp
    src/sketch/RegionId.cpp
    # --- SKETCH-ON-FACE W1: face-boundary projection (SCHEMA §7.6) ---
    src/sketch/FaceBoundaryProjector.cpp
    src/session/FaceProjection.cpp
    # --- WP-P: project picked body edges / face outlines into the ACTIVE sketch
    #     plane (`ProjectToSketchPlane`, SCHEMA §7.6). Read-only and head-copy
    #     like its neighbour, but SNAPSHOT-FENCED: its answer is committed into a
    #     document sketch and its `projectedHash` becomes the staleness baseline. ---
    src/sketch/EdgeProjector.cpp
    src/session/ProjectToSketchPlane.cpp
    # --- COMPONENT-LIBRARY P0.1: interactive surface classification (SCHEMA §7.5) ---
    src/session/ClassifyElement.cpp
    # --- GEAR-GENERATOR G0: pure-math gear samplers (no OCCT), SCHEMA §7.3
    #     `Gear` op family (Gear Generator implementation plan, phase G0). ---
    src/kernel/gear/InvoluteMath.cpp
    src/kernel/gear/TimingMath.cpp
    src/kernel/gear/TimingTMath.cpp
    src/kernel/gear/LanternMath.cpp
    src/kernel/gear/WormMath.cpp
    # --- GEAR-GENERATOR G1: new kernel geometry capability + the gear solid
    #     builder (SCHEMA §7.3 `Gear`). ---
    src/kernel/geometry/BSpline.cpp
    src/ops/gear/GearTool.cpp
    src/ops/GearOp.cpp
    # --- W-WP2 kernel port (mirrors OneCAD-CPP src/kernel onecad_kernel lib) ---
    src/kernel/geometry/EdgeChainer.cpp
    src/kernel/modeling/FaceExtrudeProfileBuilder.cpp
    src/kernel/topology/CoplanarFacePatch.cpp
    src/kernel/topology/FacePatchResolver.cpp
    src/kernel/topology/SelectionTopologyResolver.cpp
    # --- W-WP3a: Qt-free sketch entity stack (ported from OneCAD-CPP
    #     src/core/sketch; QString/QUuid/QJson/qDebug stripped). ---
    src/sketch/SketchEntity.cpp
    src/sketch/SketchPoint.cpp
    src/sketch/SketchLine.cpp
    src/sketch/SketchArc.cpp
    src/sketch/SketchCircle.cpp
    src/sketch/SketchEllipse.cpp
    src/sketch/SketchConstraint.cpp
    src/sketch/constraints/Constraints.cpp
    src/sketch/constraints/TangentAtPoint.cpp
    src/sketch/EndpointTangency.cpp
    src/sketch/solver/EndpointTangency.cpp
    src/sketch/solver/ConstraintSolver.cpp
    src/sketch/solver/ConstraintSolverPoint.cpp
    src/sketch/solver/PointBranch.cpp
    src/sketch/solver/SolverAdapter.cpp
    src/sketch/Sketch.cpp
    src/sketch/SketchExact.cpp
    src/sketch/SketchPose.cpp
    src/sketch/ResidualGate.cpp
    src/sketch/ResidualGeometry.cpp
    src/sketch/ResidualTangency.cpp
    src/protocol/SketchTruth.cpp
    src/protocol/SolverLaneExact.cpp
    src/sketch/ConstraintApplicability.cpp    # onecad::ui selection→constraint rules
    # --- W-WP3a: loop stack (W-WP2 copied, now compiled — needs sketch types) ---
    src/loop/AdjacencyGraph.cpp
    src/loop/FaceBuilder.cpp
    src/loop/LoopDetector.cpp
    src/loop/PolygonFill.cpp
    src/loop/RegionTable.cpp
    src/loop/RegionUtils.cpp
    # --- W-WP3a: boolean op (W-WP2 copied, now compiled; include repointed to
    #     worker-local modeling/BooleanMode.h for app::BooleanMode) ---
    src/modeling/BooleanOperation.cpp
)

target_include_directories(worker_core
    PUBLIC
    ${CMAKE_CURRENT_SOURCE_DIR}/src
    ${CMAKE_CURRENT_SOURCE_DIR}/src/kernel  # kernel-internal includes: "elementmap/...", "geometry/..."
    ${CMAKE_CURRENT_SOURCE_DIR}/third_party
    ${OpenCASCADE_INCLUDE_DIR}
)

target_link_libraries(worker_core
    PUBLIC
    ${OpenCASCADE_LIBRARIES}
    Eigen3::Eigen      # REQUIRED as of W-WP2
    Boost::headers     # REQUIRED as of W-WP2
    planegcs           # vendored solver (linked now; used by W-WP3 sketch solver)
)

target_compile_definitions(worker_core PUBLIC
    ONECAD_OCCT_VERSION="${ONECAD_OCCT_VERSION}"
    ONECAD_OCCT_BUILD_ID="${ONECAD_OCCT_BUILD_ID}"
    ONECAD_OCCT_FINGERPRINT_SEED="${ONECAD_OCCT_FINGERPRINT_SEED}"
    ONECAD_KERNEL_POLICY_VERSION=${ONECAD_KERNEL_POLICY_VERSION}
)

# Proof build for the per-plan shape memo (kernel/validation/ShapeMemo.h): every reused
# measurement is taken again and a difference aborts. Slow; never for a release worker.
option(ONECAD_SHAPE_MEMO_VERIFY "Recompute and compare every remembered shape measurement" OFF)
if(ONECAD_SHAPE_MEMO_VERIFY)
    target_compile_definitions(worker_core PUBLIC ONECAD_SHAPE_MEMO_VERIFY=1)
endif()

if(OpenCASCADE_LIBRARY_DIR)
    target_link_directories(worker_core PUBLIC ${OpenCASCADE_LIBRARY_DIR})
endif()

# ---------------------------------------------------------------------------
# onecad-worker : the sidecar executable
# ---------------------------------------------------------------------------
if(NOT ONECAD_WORKER_LIBRARY_ONLY)
    add_executable(onecad-worker src/main.cpp)
    target_link_libraries(onecad-worker PRIVATE worker_core)
    # The verb table + dispatch loop, shared with onecad_worker_lib below (moved
    # out of main.cpp unchanged; P0.3, ONECAD-258).
    target_sources(onecad-worker PRIVATE src/capi/WorkerRuntime.cpp)
endif()

# ---------------------------------------------------------------------------
# onecad_worker_lib : the SAME worker as a static library behind a C ABI
# (src/capi/onecad_worker.h) for in-process hosting: the iPadOS kernel
# (ADR-0019) and onecad-app's macOS `embedded-kernel` test backend; the
# shipping macOS host is the sidecar. Recompiles worker_core's sources with
# ONECAD_WORKER_LIBRARY (compiles out the `__crash` std::abort chaos hook, and
# Debug.Busy/__slow unless ONECAD_WORKER_LIB_TEST_HOOKS), so it never shares
# objects with the sidecar. EXCLUDE_FROM_ALL: the default build and ctest are
# unchanged; scripts/build-ios-worker.sh builds and bundles it
# (docs/ios/KERNEL.md).
# ---------------------------------------------------------------------------
get_target_property(_onecad_worker_core_sources worker_core SOURCES)
add_library(onecad_worker_lib STATIC EXCLUDE_FROM_ALL
    ${_onecad_worker_core_sources}
    src/capi/WorkerRuntime.cpp
    src/capi/onecad_worker.cpp
)
# Usage requirements are read off worker_core, never restated, so the two can
# not drift. That relies on worker_core declaring them all PUBLIC; the check
# below fails configure if a PRIVATE-only one appears. (Compile options are
# directory-scoped add_compile_options, which this target inherits as well.)
foreach(_onecad_prop IN ITEMS INCLUDE_DIRECTORIES COMPILE_DEFINITIONS LINK_LIBRARIES
                              LINK_DIRECTORIES)
    get_target_property(_onecad_private worker_core ${_onecad_prop})
    get_target_property(_onecad_iface worker_core INTERFACE_${_onecad_prop})
    if(NOT _onecad_private)
        set(_onecad_private "")
    endif()
    if(NOT _onecad_iface)
        set(_onecad_iface "")
    endif()
    if(NOT "${_onecad_private}" STREQUAL "${_onecad_iface}")
        message(FATAL_ERROR "onecad_worker_lib: worker_core ${_onecad_prop} is not all PUBLIC; "
                            "mirror the PRIVATE part into onecad_worker_lib")
    endif()
endforeach()
target_include_directories(onecad_worker_lib PUBLIC
    $<TARGET_PROPERTY:worker_core,INTERFACE_INCLUDE_DIRECTORIES>)
target_compile_definitions(onecad_worker_lib
    PUBLIC $<TARGET_PROPERTY:worker_core,INTERFACE_COMPILE_DEFINITIONS>
    PRIVATE ONECAD_WORKER_LIBRARY=1
)
if(ONECAD_WORKER_LIB_TEST_HOOKS)
    target_compile_definitions(onecad_worker_lib PRIVATE ONECAD_WORKER_TEST_HOOKS=1)
endif()
target_compile_options(onecad_worker_lib PUBLIC
    $<TARGET_PROPERTY:worker_core,INTERFACE_COMPILE_OPTIONS>)
target_link_libraries(onecad_worker_lib PUBLIC
    $<TARGET_PROPERTY:worker_core,INTERFACE_LINK_LIBRARIES>)
target_link_directories(onecad_worker_lib PUBLIC
    $<TARGET_PROPERTY:worker_core,INTERFACE_LINK_DIRECTORIES>)
set_target_properties(onecad_worker_lib PROPERTIES POSITION_INDEPENDENT_CODE ON)
# Link manifest for non-CMake hosts (the Rust spike's build.rs): one
# `kind=value` per line, in link order. Static archives first, then the OCCT
# shared libraries by absolute path, then their directory for the runtime rpath.
set(_onecad_worker_link_lines
    "static=$<TARGET_FILE:onecad_worker_lib>"
    "static=$<TARGET_FILE:planegcs>")
foreach(_occt_lib IN LISTS OpenCASCADE_LIBRARIES)
    list(APPEND _onecad_worker_link_lines "dylib=$<TARGET_LINKER_FILE:${_occt_lib}>")
endforeach()
list(APPEND _onecad_worker_link_lines "rpath=${OpenCASCADE_LIBRARY_DIR}")
list(JOIN _onecad_worker_link_lines "\n" _onecad_worker_link_content)
file(GENERATE OUTPUT "${CMAKE_BINARY_DIR}/onecad_worker_lib.link"
    CONTENT "${_onecad_worker_link_content}\n")

# The embedded identity inputs (versions parsed from the sources, the exact
# fingerprint seed): onecad_worker_identity.txt for build-ios-worker.sh.
include(${CMAKE_CURRENT_SOURCE_DIR}/cmake/EmbeddedIdentity.cmake)

# A minimal executable over the C ABI, linked against onecad_worker_lib exactly
# as a host would be. Its linker map (static OCCT) or its surviving dylib
# references (-dead_strip_dylibs, shared OCCT) are the DERIVED dependency
# closure build-ios-worker.sh bundles — the OCCT toolkits the worker really
# pulls, not a hand-kept list.
add_executable(onecad_worker_link_probe EXCLUDE_FROM_ALL tools/link_probe/link_probe.cpp)
target_link_libraries(onecad_worker_link_probe PRIVATE onecad_worker_lib)
target_link_options(onecad_worker_link_probe PRIVATE
    "LINKER:-map,${CMAKE_BINARY_DIR}/onecad_worker_link_probe.map")
if(APPLE)
    target_link_options(onecad_worker_link_probe PRIVATE "LINKER:-dead_strip_dylibs")
endif()

# ---------------------------------------------------------------------------
# Testing
# ---------------------------------------------------------------------------
if(NOT ONECAD_WORKER_LIBRARY_ONLY)
    enable_testing()
    add_subdirectory(tests)
    add_subdirectory(tools/harness)
    add_subdirectory(tools/solverbench)
    add_subdirectory(tools/filletbench)
    add_subdirectory(tools/kernelbench-runner)
endif()
