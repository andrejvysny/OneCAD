# macOS performance evidence

Use a release bundle on the physical target Mac. This procedure collects a baseline;
it does not establish a latency guarantee or an 8 ms result.

## Build and identify

From the exact source tree, record `git rev-parse HEAD`, `git status --short`, and
any dirty patch. Run `scripts/package-macos.sh` and retain its output. The script
builds the release host, stages the required Bambu Studio addon, verifies the
bundled worker against the embedded manifest and runs the worker self-test. Treat
any failure or missing worker/addon as a failed prerequisite; do not substitute a
debug worker. Record the build command, toolchain, OCCT fingerprint and SHA-256
of the final host, bundled worker, manifest and addon component. Keep this
companion record with the trace; session metadata does not contain these hashes.
Verify the packaged addon and worker together, retaining the complete output:

```sh
ONECAD_REQUIRE_WORKER=1 ONECAD_WORKER_PATH="$APP/Contents/MacOS/onecad-worker" \
  ONECAD_TEST_ADDON_COMPONENT="$APP/Contents/Resources/addons/dev.onecad.bambu-studio/extension.wasm" \
  cargo test -p onecad-extension-host --test bambu_pipeline -- --nocapture
```

This controlled launcher test does not prove a physical Bambu Studio import or print.

Record Mac model, CPU/GPU, memory, macOS version, power source and power mode,
thermal condition, display model, resolution, scale, refresh rate and viewport
size. Record other significant workloads. Use the same conditions and fixture
hashes for comparisons, and note changes during a run.

## Capture

Use a fresh dedicated temporary QA root, not a personal profile. Prepare its
`temporary` directory and native QA marker as required by `QaPaths`, then launch
the release executable inside the verified bundle with `--qa-root <root>` and,
when using a fixture, `--open <temporary-fixture.onecad>`. Set `TMPDIR` to
`<root>/temporary`, `ONECAD_LOG_DIR` to `<root>/logs`, and optionally
`ONECAD_LIBRARY_ROOT` to `<root>/data/library`. Set `ONECAD_PERF_TRACE=1` in the
process environment. The release host uses the bundled worker. Record the exact
command and fixture SHA-256. Preserve the QA profile and logs alongside evidence.
For example, with the verified bundle path in `APP`:

```sh
PERF_ROOT="$(mktemp -d /private/tmp/onecad-perf.XXXXXX)"
printf 'onecad-native-qa-v1\n' > "$PERF_ROOT/.onecad-native-qa"
mkdir -p "$PERF_ROOT/temporary" "$PERF_ROOT/logs"
TMPDIR="$PERF_ROOT/temporary" ONECAD_LOG_DIR="$PERF_ROOT/logs" \
  ONECAD_PERF_TRACE=1 "$APP/Contents/MacOS/onecad" --qa-root "$PERF_ROOT"
```

Add `--open <temporary-fixture.onecad>` when the workload requires a prepared
fixture. Keep the shell and its `PERF_ROOT` value for evidence collection.

With tracing enabled, the shared recorder writes `session-*.json` and numbered
`trace-*.csv` batches under `<root>/performance`. Without the exact value `1`, no
performance exporter starts and no performance directory is created by tracing.
Export runs periodically; normal host exit requests a nonblocking export. That
request is **not** a disk completion acknowledgement, and the final batch may be
lost on exit. Retain completed CSV files, metadata and logs; do not analyze
`.partial` files as completed batches. Capture enough steady-state data before
exiting and report missing batches, exporter errors and dropped records. Each CSV
header contains sampled loss/export counters; these can race with recording, and
absence of reported loss is not proof that the final buffer was persisted.

The schema and shared stage definitions are in [iPad performance evidence](../ios/PERFORMANCE.md#numeric-schema-1).
Only stages actually emitted by the desktop run apply. Do not infer desktop input
or frame events from iOS-only instrumentation. Preserve raw samples and report
sample counts, warm-up, p50/p95 and failures or cancellations; do not omit failed
runs from the results.

## Workloads and interpretation

Record a reproducible 10-definition, 20-occurrence assembly case: fixture identity,
constraints, actions, number of attempts and successful, failed and cancelled
outcomes. Record a separate 40-step modeling baseline with its exact document,
operation sequence, warm-up and repeated measurements. The existing
`crates/onecad-app/tests/perf_baseline.rs` supplies a 40-step real-worker replay
and early, middle and tail edits; run its `regen_baseline_forty_feature_part` test
with `ONECAD_REQUIRE_WORKER=1` and the verified worker. Record its Rust build
profile separately: its default test profile is not the release desktop host, and
its measurements do not establish interactive latency. Retain raw samples and
logs for both. If either fixture or a relevant timing stage is unavailable, mark
the case unmeasured rather than inventing a result. Compare only matching artifacts,
workloads and host conditions.

CPU spans measure their named code paths. `CadSubmit` is an internal queue
submission span; GPU completion callbacks report completion of queued work, not
physical presentation. `PreviewDisplayed` means renderer acceptance, and
`PreviewDrawSubmitted` means a draw was queued. None measures input-to-visible
latency. Use separately recorded presentation or external observation evidence
for visible outcomes; do not derive it from these events.

## Before/after check of the scheduling and memory changes

Build one release bundle from commit `7097e1eb` ("before") and one from the tree under
test ("after"). Capture both with the same Mac, display, window size, fixture and
actions, in alternating order, at least three runs each. Stage codes and skip reasons
are in the [schema](../ios/PERFORMANCE.md#numeric-schema-1). Every desktop UI frame
that shows the viewport records `CadSubmit` (23) or `CadSkipped` (21), so their sum
counts those frames. No Apple result exists yet: the expected values come from
Linux tests without a real GPU.

1. **Orbit.** Open the largest fixture and orbit steadily for 10 s. Count `CadSubmit`
   and `CadSkipped` with reason 2, and list runs of consecutive skips. Expected after:
   no reason 2 during the orbit. Reason 1, a busy renderer, can remain.
2. **Hover.** With one face selected, move slowly over ten faces and stop on each.
   Expected after: one `CadSubmit` per change of the hovered face or edge, and the
   selection never blinks. In a Metal frame capture, a hover draw with a still camera
   has only the CAD pass.
3. **Held handle.** Drag an Extrude distance, then a Move / Rotate gizmo, and hold each
   still for 10 s with the button down. Expected after: once the preview has arrived,
   no new 21 or 23 records, except about two a second while a text cursor blinks.
   Repeat during a slow Save: the value dragged meanwhile must arrive when it ends.
4. **Full-screen scale.** Enter full screen on each available display, then shrink the
   window. Expected after at 2x: a picture at every size, where larger viewports can be
   softer. A window of 1512x982 points is drawn at 0.875 of native resolution, 1728x1117
   and 1920x1080 at 0.75, and 2560x1440 at 0.5. Text stays sharp, and the model is
   sharp again in a small window. Judge the appearance by eye.
5. **Commit after 40 features.** In an unsaved document with at least 40 features, add
   three more and time each from Create to the new body, with
   `RUST_LOG=info,onecad_app=debug`. Expected after: a `checkpoint: automatic` line with
   `kept=true` follows a commit that replayed eight or more steps and did not end in a
   sketch, and the next commit is shorter because it starts there. The result of undo
   and redo must match the "before" build.
6. **iPad.** With a Release build, drag a fillet or cut value for 10 s, then hold it, then
   orbit and stop. Expected after: the display link pauses in both still phases, and the
   next touch draws at once. Then open three documents and trigger a memory warning.
   The log reports `released_bytes` and, only if the open document needs it,
   `lowered_scale`. The document, its undo history and the parked tabs must survive.

Record each step as pass, fail or not run, with the raw trace. Do not fill in a missing
measurement from the expected values.

## Admitted CPU ownership regressions

The native-host inventory includes `denied_prepare_preserves_viewport_and_retries_after_release`
and `three_documents_repeat_unchanged_geometry_sketch_captures_and_undo` under
`app_logic_tests::display_budget_delivery_tests::capture_pressure_tests`. Run
them with the required production worker and Metal prerequisites. Retain their
per-cycle ledger output with the exact source and worker hashes.

These tests saturate the unchanged aggregate ledger, cancel queued preparation
by invalidating its generation, deliver the actual terminal message through the
production editor handler, and retry preparation. Repeated unchanged cycles
must return to exactly the same retained byte count. Separate tab closures
replace the active document while preparation waits; an explicitly retained
source must keep its closing owner alive until its final drop. Normal lifecycle
polling must then release that owner, and stopping all documents must return the
ledger to zero.

This is admitted allocation accounting and injected cancellation while admission
waits. It does not measure process RSS, driver memory, physical input, or
cancellation inside already-running CPU preparation.
