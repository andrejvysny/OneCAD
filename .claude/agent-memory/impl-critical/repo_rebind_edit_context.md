---
name: repo-rebind-edit-context
description: ONECAD-537 persisted anchorStale flag + ResolveRefs editContext {postUpstreamEdit} — where staleness is marked, the stale/fresh request split, capability gate, refusal vs transport, component lane context-free
metadata:
  type: project
---

How persisted-id, projection-source and repair-dialog rebinds decide the §7.5 edit
context (implemented 2026-12-16 in worktree agent-aed9e8209b541754a, uncommitted at the
time). An earlier, different design (per-entry `evidenceBasis` hashes, `editedFrom` on
ResolveRefs) lived on `fix/hardening-pass-next` / `fix/macos-hardening-integration`
(b31e2b8c … 8a89b9f7) and was never merged to master — do not assume its symbols exist.

**Why:** after an upstream content edit a stored world-point anchor can decide a
congruent-twin descriptor tie (prong L's colour lands on prong R). ExecutePlan has the
§10 veto via `editedFrom`; ResolveRefs had none, so the rebind was kept closed after edit
publishes. Claim-free lanes (undo, redo, reopen, restart) carry no claim at all.

**How to apply:**

- Wire: ResolveRefs `editContext: {"postUpstreamEdit": true}` (omitted when no stale ref);
  worker maps it to `em::LadderEditContext{post_upstream_edit}`; malformed value is a
  PROTOCOL_ERROR (unlike ExecutePlan's tolerant `editedFrom`). Hello capability
  `resolveRefs.editContext`; `WorkerManager::resolve_refs_post_edit` refuses locally
  (`resolve_edit_context_unsupported`, OpFailed Unsupported) on a worker without it.
- `GeometryEngine::resolve_refs_post_edit` has a fail-closed DEFAULT body, so test
  backends/wrappers that don't override it refuse instead of resolving context-free.
- Persisted flag: `ElementEntry.anchor_stale` (serde `anchorStale`, omitted when false;
  `preserved_fields` treats explicit `false` as canonical omission). Older builds refuse a
  file carrying `true` (no flatten `extra` on ElementEntry).
- Marking: `DocumentRuntime::after_mutation` → `note_anchor_lineage` compares
  `regen::record_fingerprints` (per-record hash incl. index; suppressed marker) over the
  common prefix. Any change ⇒ mark ALL anchored non-quarantined entries (+ staged) and set
  `head_behind`; append/truncate/SetRollback mark nothing (`records()` is the full list,
  not the effective one). `note_content_edit` (where the §7.2 claim is recorded) also
  calls `mark_upstream_edit`. Sketch geometry reaches the record only at `finish_sketch`
  (`sketch_record_op`), so a sketch edit marks at finish. Publish → `settle_anchor_lineage`. New evidence stamped stale if
  `head_behind` (promotion/face entry/staging before the edit is published).
- Clearing: only fresh evidence replaces the entry. NO restamp on rebind — an unlocked
  post-publish pass must not bump `persisted_generation` (onecad-ui capture fences on it).
- `rebind_entries_report` → `resolve_rebind_refs`: fresh refs via `resolve_refs`, stale via
  `resolve_refs_post_edit`, each reply validated against its own subset, shared revision.
  Refusal ⇒ `RebindReport.refused` (counted unresolved, NOT a transport failure, pass
  terminal). `rearm_rebind_after_publish()` now re-arms after EVERY publish (budget still
  bounds transport retries).
- Repair dry runs (`resolve_refs_with`, legacy seed edge) go through `dry_run_refs`:
  per-ref split keyed on the PRIMARY element's persisted entry flag; refusal is an error.
- Component working runtimes: `rebind_context = ContextFree` (mark nothing, ignore flags)
  — a symmetric definition must keep replaying; root-copied stale flags resolve
  context-free there (open risk).
- Tests: `document_runtime/tests/anchor_staleness.rs` (FakeBackend `post_edit_supported`,
  `post_edit_outcome`, `resolve_log`), `worker/manager/resolve_context_tests.rs`,
  real worker `tests/reference_lifecycle/edit_context.rs` (U prism: tip twin at
  (-20,5,12.5), cap at z=25; depth 25→26), fixture `resolve_refs_edit_context.ndjson`.
- Gotcha: an anchor-only dry run (`intent: None`) of a stale element is refused by design
  (v6 blanket veto); and the full-evidence ladder itself goes Ambiguous when an edit cuts a
  face's area a lot (fillet_overflow r=11.2: 0.83 / margin 0.087 vs the bottom face). Measure
  both lanes via `wm.resolve_refs` vs `wm.resolve_refs_post_edit` before blaming the context.
- Known residuals: an appended/truncated body transform (Move) marks nothing; marking is
  not per-body (over-marks twins on untouched bodies); op-input anchors in claim-free
  ExecutePlan replays still lack the veto.
