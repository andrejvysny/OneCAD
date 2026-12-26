# OneCAD Worker Protocol — Wire Contract (SCHEMA)

Status: canonical. Protocol version `1`. Both the C++ sidecar (`worker/`) and the
Rust core (`crates/onecad-protocol`) implement against this document
verbatim. Any change requires a fixture bump + cross-track sign-off (see
[§13 Versioning](#13-versioningchange-policy)).

The transport is **stdio between the Rust core (parent) and one C++ worker
process (child)**. `stdout` carries frames only; all logs go to `stderr`
(grep-gated). There is **no JavaScript on this path** — only `serde_json` (Rust)
and `nlohmann::json` (C++) parse envelopes — so `u64` integers are safe as JSON
numbers (both round-trip `u64` losslessly). The frontend never sees a raw
envelope; it receives projection DTOs from Rust.

All multi-byte integers and floats are **little-endian**.

Reference: this contract realizes the decisions in the migration plan
`~/.claude/plans/act-as-senior-software-transient-popcorn.md` ("Key protocol
decisions", "Architecture (final)"). The 7 invariants in [§11](#11-invariants)
are the correctness spine; every verb below is defined so as not to violate them.

---

## Table of contents

1. [Frame layout (OCW1)](#1-frame-layout-ocw1)
2. [Identifier & scalar types](#2-identifier--scalar-types)
3. [Envelope shapes](#3-envelope-shapes)
4. [JSON encoding rules](#4-json-encoding-rules)
5. [Logical lanes, chunking & flow control](#5-logical-lanes-chunking--flow-control)
6. [Handshake](#6-handshake)
7. [Verb catalogue](#7-verb-catalogue)
8. [Error taxonomy](#8-error-taxonomy)
9. [NeedsRepair payload](#9-needsrepair-payload)
10. [Resolution ladder](#10-resolution-ladder)
11. [Invariants](#11-invariants)
12. [Signatures](#12-signatures)
13. [Versioning/change policy](#13-versioningchange-policy)
14. [Changelog](#14-changelog)

---

## 1. Frame layout (OCW1)

Every message — control or bulk — is one **frame**:

```
offset  size            field
0        4 bytes        magic   = "OCW1" = 0x4F 0x43 0x57 0x31  (u32 LE 0x3157434F*)
4        4 bytes        jsonLen (u32 LE)   length of the JSON envelope in bytes
8        4 bytes        binLen  (u32 LE)   length of the binary tail in bytes
12       jsonLen bytes  json    UTF-8 JSON envelope (no BOM, no trailing NUL)
12+jsonLen  binLen bytes binary tail (raw bytes; addressed by the envelope "bin" table)
```

\* The magic is the ASCII bytes `O C W 1` in stream order. Written/read as the
4-byte sequence `4F 43 57 31`. Implementations MUST compare the 4 bytes, not an
endian-decoded integer, to avoid endianness confusion. (`"OCW1"` as a `u32` read
little-endian is `0x3157434F`; read big-endian it is `0x4F435731`. The byte
sequence is authoritative.)

### Caps

- `jsonLen` ≤ **16 MiB** (`16 * 1024 * 1024 = 16777216`).
- `binLen` ≤ **1 GiB** (`1024 * 1024 * 1024 = 1073741824`).

A frame that declares a length over cap is a fatal `PROTOCOL_ERROR`. There is **no
resync** after a malformed frame: the reader stops, the connection is torn down,
and the worker is **restarted** (see [§8](#8-error-taxonomy)). Readers MUST NOT
attempt to scan forward for the next magic.

### Binary tail addressing

The binary tail is a flat byte region. Named sections inside it are described by a
`bin` array in the JSON envelope:

```json
"bin": [
  { "name": "mesh:body_3", "off": 0,      "len": 524288 },
  { "name": "brep:body_3", "off": 524288, "len": 91234 }
]
```

- `off` and `len` are byte offsets/lengths **relative to the start of the binary
  tail** (i.e. relative to byte `12 + jsonLen`). Both `u32`.
- Sections MUST NOT overlap and MUST lie within `[0, binLen)`.
- Section `name` is a UTF-8 string, unique within the frame.
- The order of the `bin` array is not significant; addressing is by `off`/`len`.
- The concatenation of all sections need not cover the whole tail (gaps for
  4-byte alignment are permitted); readers address only named sections.

A frame with no binary payload sets `binLen = 0` and omits `bin` (or sets `bin:
[]`).

---

## 2. Identifier & scalar types

| Type | Wire form | Notes |
|------|-----------|-------|
| `id` | JSON integer (`u64`) | Correlation id. **Rust-assigned, strictly monotonic** per connection. One request → one terminal `resp` with the same `id`. |
| `seq` | JSON integer (`u64`) | Worker's global output sequence number. Monotonic across **every** frame the worker emits on the connection. Lets Rust detect drops/reordering. |
| `documentRevision` | JSON integer (`u64`) | **Rust-owned document revision (an edit counter); ADVISORY stamp, NOT a fencing token (D4).** The worker MUST NOT reject a request on `documentRevision` (a post-edit regen legitimately runs ahead of the worker's last-accepted head). It is carried in `ExecutePlan.args`, stored in the prepared scratch, and **adopted** as the worker head's `documentRevision` at `AcceptPrepared` (worker frame stamps thereafter echo it). See [§7.2](#72-regen--executeplan). |
| `workerEpoch` | JSON integer (`u64`) | Incremented by Rust on every worker (re)start / `ResetSession`. **Fencing token.** |
| `snapshotId` | JSON integer (`u64`) | Identifies one published geometry snapshot. Bodies/maps/signatures/meshes of one publish share it (Invariant 4). |
| `jobId` | JSON integer (`u64`) | Rust-assigned id for one `ExecutePlan` job. Idempotent: re-sending the same `jobId` is a no-op if already prepared. |
| `sketchRevision` | JSON integer (`u64`) | Rust-owned sketch revision. |
| `gestureId` | JSON integer (`u64`) | Rust-assigned drag-gesture id. |
| `streamId` | JSON integer (`u64`) | Worker-assigned bulk-stream id, unique per connection. |
| `BodyId` | JSON string | Opaque, globally unique (e.g. `"body_7"`). **Minting is split (D1):** a **NewBody** body is **worker-minted deterministic** `body_<opId>` (the `opId` is the Rust-minted op record id, so replay is stable); an op whose result is **N > 1 ordered bodies** (today: a boolean split; the rule is generic to any N-body op, e.g. a multi-solid import) mints `body_<opId>:<k>` with deterministic `k`-ordering, while an op producing exactly **one** new body normally mints the plain `body_<opId>` form. **Pattern V2 is a source-preserving exception:** non-fused count `N` creates `N−1` ordinal children, and fused V2 creates no new body because it modifies source in place. Rust **adopts** these ids from `planStep` `bodyEvents` at `AcceptPrepared` time, validating format (`body_` prefix + a known `opId` in the plan) and uniqueness, and **rejects** the prepared plan (`PROTOCOL_ERROR`, discard — never publish) on malformation/collision. All *other* body ids (bodies loaded from a saved document) stay Rust-minted; **imported** bodies (§7.3 `ImportStep`) are worker-minted ordinal children under the N-body rule above. See [§7.2](#72-regen--executeplan). |
| `ElementId` | JSON string | Opaque, Rust-minted, **globally unique and DOES NOT embed BodyId** (e.g. `"el_00000000000004a1"`). Partition membership (which body an element belongs to) is a *mapping*, never encoded in the id. |
| `TopoKey` | JSON string | **Snapshot-scoped** topology address: `"<kind>:<index>"`, kind ∈ `f` (face) / `e` (edge) / `v` (vertex) / `b` (body). Example `"f:22"`. Valid only within the `snapshotId` that produced it. NEW scheme (OneCAD-CPP used path-style ids; this protocol uses compact snapshot-scoped TopoKeys promoted on demand to `ElementId`). |
| hash | JSON string, lowercase hex, no `0x` | 64-bit hash → 16 hex chars (e.g. `"cbf29ce484222325"`). SHA-256 → 64 hex chars. Applies to `expectedBaseHash`, `historyPrefixHash`, all signatures, `brepContentHash`, `contentHash`, `tolerancePolicyHash`, `solverPolicyHash`, `occtFingerprint`, chunk `sha256`. |
| coordinate / scalar geometry | JSON number (`f64`) | Subject to [§4](#4-json-encoding-rules) float rules. |

**Fencing (D4).** A session-mutating request is fenced on **`workerEpoch` +
`expectedBaseHash` ONLY**: the worker rejects with `PROTOCOL_ERROR` (Rust reconciles
via `GetWorkerHead`) when the request's `workerEpoch` does not match the head epoch,
or its `expectedBaseHash` does not equal the head `historyPrefixHash`.
`documentRevision` is **NOT** a fencing token — it is a Rust-owned advisory stamp
(an edit counter) that the worker stores and **adopts** as its head at
`AcceptPrepared` (see [§7.2](#72-regen--executeplan)). Fencing on it would reject
every legitimate post-edit regen, whose `documentRevision` runs ahead of the
worker's last-accepted head.

---

## 3. Envelope shapes

Every envelope is a JSON object with `v` (protocol version, `1`) and `t` (frame
type). Types: `hello`, `req`, `resp`, `progress`, `event`, `cancel`, `credit`,
`chunk`.

Frames **originating from the worker** (`resp`, `progress`, `event`, `chunk`)
carry a **stamp**: `documentRevision`, `workerEpoch`, `snapshotId`, `seq`, and
`jobId` where a job is in flight. Frames from Rust (`req`, `cancel`, `credit`)
never carry the stamp.

### 3.1 `req` (Rust → worker)

```json
{
  "v": 1,
  "t": "req",
  "id": 42,
  "verb": "Tessellate",
  "lane": "control",
  "args": { "...": "verb-specific" },
  "bin": []
}
```

- `lane`: `"control"` (default) or `"bulk"`. Omitted ⇒ `"control"`.
- `bin`: optional; present when the request carries a binary payload (e.g.
  `LoadBodies`).

### 3.2 `resp` (worker → Rust, terminal — exactly one per request `id`)

```json
{
  "v": 1,
  "t": "resp",
  "id": 42,
  "ok": true,
  "result": { "...": "verb-specific" },
  "documentRevision": 17,
  "workerEpoch": 3,
  "snapshotId": 5012,
  "jobId": 88,
  "seq": 921,
  "bin": []
}
```

On failure:

```json
{
  "v": 1, "t": "resp", "id": 42, "ok": false,
  "error": { "code": "OP_FAILED", "message": "…", "detail": { }, "retriable": false },
  "documentRevision": 17, "workerEpoch": 3, "snapshotId": 5012, "seq": 922
}
```

Exactly one terminal `resp` is emitted per request `id`. `ok` MUST be present.
`result` present iff `ok:true`; `error` present iff `ok:false`. `jobId` present
only where a job is associated.

### 3.3 `progress` (worker → Rust, non-terminal)

```json
{
  "v": 1, "t": "progress", "id": 42,
  "phase": "tessellating", "fraction": 0.4, "message": "body 2/5",
  "documentRevision": 17, "workerEpoch": 3, "snapshotId": 5012, "seq": 900
}
```

`fraction` ∈ `[0,1]` optional. Progress frames are informational and MUST NOT be
required for correctness.

### 3.4 `event` (worker → Rust, non-terminal)

Structured, correlation-scoped domain events. Used by `ExecutePlan` for per-step
results (see [§7.2](#72-regen--executeplan)).

```json
{
  "v": 1, "t": "event", "id": 42, "event": "planStep",
  "stepIndex": 3, "payload": { "...": "event-specific" },
  "documentRevision": 17, "workerEpoch": 3, "snapshotId": 5012, "jobId": 88, "seq": 905
}
```

**Serialization fallback (kernel-hardening WP-H, 2026-09-05).** A producer MUST
NOT hand the encoder a value §4 forbids (`NaN`/`±Infinity` — sanitise at the
producer). When an envelope nevertheless fails to serialize, the frame KIND is
preserved: a terminal `resp` becomes an error `resp` (`OP_FAILED`, "response
serialization failed") carrying the original stamp and **no binary tail**
(`binLen` 0, no `bin` table — the previous fallback shipped the unserialisable
response's tail behind a JSON envelope with no `bin` table, a live wire-fidelity
defect measured red-first 2026-09-05); a non-terminal `event` becomes an `event`
of the SAME `event` kind, `id`, `jobId` and `stepIndex` whose `payload` is
exactly `{ "stepIndex": <the envelope's stepIndex>, "status": "Failed",
"diagnostics": [ { "severity": "error", "code": "EVENT_SERIALIZATION_FAILED",
"message": "…" } ] }` — the minimum a `planStep` reader requires (Rust
`parse_plan_step` demands `stepIndex` and cross-checks it; the real `planStep`
payload carries no `status` key and Rust reads none — the step's Ok/Failed
verdict comes from the terminal's `perStepResults`, so the substitute's
`status` is informational) — so Rust parses it as a WELL-FORMED step carrying
one error-severity diagnostic, never as a `PROTOCOL_ERROR`. A substituted
`planStep` carries none of the step's `bodyEvents` or `elementMapDelta`, so
the worker MUST roll that step back and report it with the EXISTING §7.2
enum value `status: "opFailed"` in the terminal's `perStepResults` (same
diagnostic, `stage: "wire"`), stop the plan there (`stoppedReason: "opFailed"`,
`lastValidStep` = the step before) and prepare nothing past it — Rust never
publishes a snapshot whose lineage it did not receive (the pre-WP-H fallback
was loud by accident; this keeps it loud by rule). A substituted `needsRepair`
event is left as is: that step already stops the plan and publishes nothing,
and its outcome rides `perStepResults`. The request's terminal
`resp` still follows (an event is never turned into a terminal; `planStep` is the only
event kind the worker emits today, and a new kind MUST define its own minimal
substitute payload here); a `progress` frame that fails to serialize is dropped
(§3.3: informational). `EVENT_SERIALIZATION_FAILED` is a diagnostic `code`
(open, unknown = opaque), not a publication `reasonCode`.

### 3.5 `cancel` (Rust → worker)

```json
{ "v": 1, "t": "cancel", "id": 42 }
```

Cancels the in-flight request `id`. The worker MUST still emit a terminal `resp`
for `id` with `error.code = "CANCELLED"` (cancellation is cooperative; the
terminal frame is **never dropped**). If `id` is already complete, `cancel` is a
no-op.

### 3.6 `credit` (Rust → worker) — bulk flow control

```json
{ "v": 1, "t": "credit", "lane": "bulk", "bytes": 4194304 }
```

Grants `bytes` of additional bulk-lane byte budget. See
[§5.3](#53-byte-budget-flow-control).

### 3.7 `chunk` (worker → Rust) — bulk stream frame

Two kinds, discriminated by `kind`:

Manifest (first frame of a stream):

```json
{
  "v": 1, "t": "chunk", "id": 42, "streamId": 700, "kind": "manifest",
  "purpose": "mesh", "count": 8, "totalBytes": 4194304,
  "sha256": "…64 hex…", "meta": { "bodyId": "body_3", "lod": "coarse", "format": "MESH1" },
  "documentRevision": 17, "workerEpoch": 3, "snapshotId": 5012, "jobId": 88, "seq": 906
}
```

Data (frames `index` 0…`count`-1):

```json
{
  "v": 1, "t": "chunk", "id": 42, "streamId": 700, "kind": "data",
  "index": 0, "byteOffset": 0,
  "bin": [ { "name": "chunk", "off": 0, "len": 524288 } ],
  "documentRevision": 17, "workerEpoch": 3, "snapshotId": 5012, "jobId": 88, "seq": 907
}
```

The receiver assembles the payload by `byteOffset`, verifies assembled length ==
`totalBytes` and SHA-256 == `sha256`, then hands the buffer off. `purpose` ∈
`"mesh"` | `"brep"`. See [§5.2](#52-chunked-bulk-streams).

---

## 4. JSON encoding rules

- **camelCase** for all object keys and enum-tag string values (e.g. `opType`,
  `documentRevision`, `"throughAll"` — but see op `opType`/`kind` tags which keep
  their PascalCase spelling as domain type names, e.g. `"Extrude"`,
  `"ThroughAll"`, `"Union"`, matching OneCAD-CPP `operationTypeName`).
- **64-bit hashes are hex strings**, never numbers ([§2](#2-identifier--scalar-types)).
- **`NaN`, `+Infinity`, `-Infinity` are rejected** on read → `PROTOCOL_ERROR`.
  Producers MUST NOT emit them. A number literal that overflows an IEEE-754
  double (e.g. `1e400`, anywhere in the frame, read or ignored) is such a value.
  The worker cannot correlate an unparseable request, so it handles it as a
  malformed frame ([§1](#1-frame-layout-ocw1) no-resync rule): a `stderr` log, no response,
  and a clean exit with status 2 — never an abort (kernel audit 2026-11-11 #20).
- **`-0` is normalized to `0`** by producers; readers treat `-0.0` and `0.0` as
  equal.
- No trailing whitespace requirement; parsers MUST accept minified JSON.
- Unknown object keys are **ignored** by readers (forward-compat), except inside a
  frame header (`v`,`t`,`id`,`ok`) where they are errors. Op params carry unknown
  keys forward (Rust `flatten extra`); the worker ignores keys it does not know.
- Duplicate keys in one object → `PROTOCOL_ERROR`.
- Integers that exceed their declared width (`u64`) → `PROTOCOL_ERROR`.

---

## 5. Logical lanes, chunking & flow control

### 5.1 Lanes

Two **logical** lanes multiplex over the single stdio frame stream:

- **control** — requests, responses, progress, events, cancel, credit,
  handshake, all diagnostics and NeedsRepair state. Never blocked by flow
  control. Small, latency-sensitive.
- **bulk** — chunk streams carrying MESH1 meshes and BREP blobs. Subject to
  byte-budget credit.

Because meshes/BREP are **chunked**, control frames (cancel, progress, credit)
**interleave** with bulk frames: a cancel or a solver response is never stuck
behind a 50 MB mesh. A worker that has bulk data to send MUST yield the writer
between bulk frames so pending control frames go out first.

### 5.2 Chunked bulk streams

A bulk payload is transmitted as one stream: a **manifest** frame followed by
`count` **data** frames ([§3.7](#37-chunk-worker--rust--bulk-stream-frame)). The
terminal `resp` of the producing verb references the stream(s) it emitted, e.g.:

```json
"result": { "meshes": [ { "bodyId": "body_3", "streamId": 700,
  "format": "MESH1", "totalBytes": 4194304, "sha256": "…" } ] }
```

The worker MAY inline a small bulk payload (≤ negotiated `chunkSize`, default
**1 MiB**) directly in the terminal `resp`'s binary tail instead of opening a
stream; in that case the `resp` result references a `bin` section name rather than
a `streamId`. Payloads larger than `chunkSize` MUST be chunked so control frames
interleave.

Stream integrity: the manifest's `sha256` is the SHA-256 of the concatenated
payload bytes (all data frames in `byteOffset` order). A mismatch is a
`PROTOCOL_ERROR` → restart.

### 5.3 Byte-budget flow control

Bulk data flows worker → Rust. Rust grants credit; the worker spends it:

- Rust sends `credit{lane:"bulk", bytes:N}` control frames.
- The worker MUST NOT have more than the outstanding-credit total of **bulk
  payload bytes** (sum of data-frame `bin` lengths) in flight beyond what has been
  granted. When credit is exhausted it pauses the bulk stream (control frames keep
  flowing).
- Rust replenishes credit as it consumes/assembles. Initial credit is granted at
  handshake (`initialBulkCredit`, default **8 MiB**).
- Manifest and control frames do **not** consume bulk credit.

### 5.4 Never-dropped classes

Cancellation acknowledgements, terminal `resp` frames (including error terminals),
and NeedsRepair state are control-lane and MUST NEVER be dropped or coalesced away
by flow control or backpressure.

---

## 6. Handshake

Immediately after spawn, the worker emits an unsolicited `hello` frame (it is the
only worker frame with `t:"hello"` and no request `id`). Rust reads it before
sending any `req`.

Worker → Rust:

```json
{
  "v": 1,
  "t": "hello",
  "seq": 0,
  "result": {
    "protocolVersion": 1,
    "workerVersion": "0.1.0",
    "occt": { "version": "8.0.1", "fingerprint": "9a1c33f0e7b24d10" },
    "quantizationVersion": 1,
    "solverPolicyVersion": 4,
    "capabilities": [
      "op.sketch", "op.extrude", "op.revolve", "op.loft", "op.fillet", "op.chamfer",
      "op.boolean", "op.boolean.tools", "op.hole", "op.hole.points",
      "op.importStep", "solver.planegcs", "tessellate.mesh1",
      "io.step", "io.step.import", "io.stl", "io.obj", "checkpoint.v1",
      "constraint.tangentAtPoint", "plan.preview", "resolveRefs.editContext"
    ],
    "limits": { "chunkSize": 1048576, "initialBulkCredit": 8388608 }
  }
}
```

`capabilities` above is an illustrative subset. The authoritative list is the
worker's `make_hello_result_impl` (`worker/src/capi/WorkerRuntime.cpp`). Rust
gates optional operations on their advertised capabilities. Critical imported
face certificates additionally require `importSourceIdentityV1` on the current
connection, including after a worker restart. The capability MUST NOT be
advertised until the producer and all consumer paths below are implemented.

Rust verifies `protocolVersion == 1` and applies the fingerprint policy
(migration plan; V1/V2 §8): matching fingerprint ⇒ proceed; mismatch ⇒ warn →
deterministic rebuild → read-only on failure. Rust then drives
[`OpenSession`](#71-lifecycle).

- `occt.fingerprint`: 64-bit hash of `{occtVersion, sourceCommit,
  normalizedBuildOptions, buildId, kernelPolicyVersion}`. Governs
  BREP/checkpoint cache compatibility. Per-operation `occtOptions` remain part
  of operation/history hashing and are not duplicated into this global value.
- `quantizationVersion`: descriptor quantization scheme (currently `1` = `1e-6`
  quantization, FNV-1a 64-bit; see [§10](#10-resolution-ladder)).
- `solverPolicyVersion`: PlaneGCS policy/tuning revision.

---

## 7. Verb catalogue

Conventions: each verb shows `args` (request) and `result` (success response).
Only the verb-specific bodies are shown; the outer frame wrapping is per
[§3](#3-envelope-shapes). Fencing tokens `documentRevision`/`workerEpoch` appear
in `args` for every session-mutating verb.

### 7.1 Lifecycle

#### Hello
Emitted unsolicited by the worker; see [§6](#6-handshake). Not a `req`.

#### Shutdown
Graceful stop. Worker flushes, replies, then exits 0.

```json
// req.args
{}
// result
{ "goodbye": true }
```

#### OpenSession

```json
// req.args
{
  "documentId": "doc_1",
  "documentRevision": 0,
  "workerEpoch": 3,
  "tolerancePolicy": { "linear": 1e-7, "angular": 1e-9, "tolerancePolicyHash": "b2c9…" },
  "mode": "determinism"
}
// result
{ "sessionOpen": true, "workerHead": { "documentRevision": 0, "snapshotId": 0 } }
```

`mode` ∈ `"determinism"` (single-threaded OCCT, `parallel:false`, reproducible)
| `"fast"` (parallelism permitted; must still satisfy Invariant 5 — never change
IDs/mappings, only performance). One session per document (V1).

#### CloseSession

```json
// req.args
{ "documentId": "doc_1", "workerEpoch": 3 }
// result
{ "sessionClosed": true }
```

#### ResetSession
Drops all session + scratch state, **increments `workerEpoch`** (Rust echoes the
new epoch in subsequent requests), keeps the process alive.

```json
// req.args
{ "documentId": "doc_1", "workerEpoch": 3 }
// result
{ "reset": true, "workerEpoch": 4 }
```

#### GetWorkerHead
Reconciliation probe after a suspected desync (no side effects). It is ALSO the
liveness probe (§8), which is why it is answered from a dedicated **status
thread** (kernel-hardening WP-H, 2026-09-05): the worker answers it without
waiting for the kernel lane, so a long-running op — a large STEP import, a fine
tessellation, a Tier B check on a B-spline face — no longer reads as a hung
worker. The status thread is an implementation detail with NO wire
representation (§5.1's two lanes are unchanged); what the wire promises is the
response below within **100 ms from dequeue to the write attempt, given a
drained stdout** (the single frame writer is a mutex; a bulk frame blocked on
a pipe Rust is not draining holds it, which is Rust's own backpressure) **and
outside the two short session-mutex holders** (the base clone at the start of a
plan and a `BindElementIds` batch, both bounded by model size — a recorded
limit, not a promise of 100 ms through them), while any kernel-lane job is in
flight, and the two additive fields that let Rust
tell a slow op from a wedged one. A producer MAY omit both new keys (the stub
did before it mirrored them): absent `inflight` reads as `null`, absent
`hasRestoredBase` as `false`.

```json
// req.args
{}
// result
{ "documentRevision": 17, "workerEpoch": 3, "snapshotId": 5012,
  "historyPrefixHash": "7f1a…", "hasScratch": false,
  "hasRestoredBase": false,                                   // WP-H, additive
  "inflight": { "verb": "ExecutePlan", "id": 42, "jobId": 88,  // WP-H, additive
                "ageMs": 12034, "sinceProgressMs": 340 } }      //   | null
```

- `inflightJobs` (additive): an array of **0..=2** currently executing jobs,
  one kernel job and one solver job at most. Each record has `kind` (`"kernel"`
  or `"solver"`), `verb`, unique OCW1 request `id`, optional plan `jobId`, `ageMs`
  and `sinceProgressMs` with the same clock semantics as `inflight`. Records
  have distinct IDs and kinds. Status probes are excluded. Readers reject
  oversized/malformed arrays; absence means use the legacy `inflight` view.
  Idle is `[]`. The legacy `inflight` is unchanged and remains kernel-only, so
  older readers keep working without an OCW1/ABI version bump. Both views are
  captured from the same active-job snapshot. Queue admission is tracked by
  the in-process crash journal independently of active-job clocks.

- `inflight` (additive, WP-H): the KERNEL-lane job being executed when the probe
  was answered, or `null`. `ageMs` is measured from the moment the job was
  dequeued; `sinceProgressMs` from the last NON-terminal frame that job emitted
  (`progress`, `event` or `chunk`) and equals `ageMs` while it has emitted none.
  Solver jobs remain excluded from this legacy field. `SolveDrag` retains its
  separate 250 ms interaction timeout; ordinary Upsert/Regions are supervised
  as described below. The status thread reads only the session's scalar head
  (`documentRevision`, `workerEpoch`, `snapshotId`, `historyPrefixHash`,
  `hasScratch`, `hasRestoredBase`) under the session mutex and the dispatcher's
  own bookkeeping; it never touches a shape. `hasRestoredBase` (additive, WP-H)
  is true while a [`RestoreCheckpoint`](#restorecheckpoint) result is waiting
  for the plan that names it (§7.2 `baseCheckpoint`). Its whole lifetime, in one
  place: set by `RestoreCheckpoint`; **survives** `DiscardPrepared` and a failed
  prepare; dropped at `AcceptPrepared` of the plan that used it; dropped by any
  plan WITHOUT `baseCheckpoint` before that plan is fenced; cleared by
  `OpenSession` / `ResetSession`. Between `store_prepared` and `AcceptPrepared`
  of a `baseCheckpoint` plan `hasScratch` and `hasRestoredBase` are BOTH true.
  Time a job spends blocked on bulk credit (§5.3) is Rust's wait, not the
  worker's: it counts as progress, so `sinceProgressMs` restarts when credit
  arrives and a credit-starved sender can never read as wedged.

### 7.2 Regen — ExecutePlan

Regen is an **ExecutePlan** model (NOT per-op). Rust compiles an immutable plan;
the worker executes step-by-step into **scratch job state** (never mutating the
active session mid-plan), streams per-step `event`s, stops at the first
failure/NeedsRepair preparing snapshot `m−1`, and ends with a terminal
`PlanPrepared` resp. Rust then publishes (`AcceptPrepared`) or drops
(`DiscardPrepared`). An interactive single-op commit is a plan of length 1.

#### ExecutePlan

```json
// req.args
{
  "jobId": 88,
  "documentRevision": 17,
  "workerEpoch": 3,
  "expectedBaseHash": "7f1a2b3c4d5e6f70",     // opaque base token (Rust-minted)
  "prefixHashes": [ "a1b2…", "c3d4…", "e5f6…" ],  // opaque per-executed-op tokens
  "baseCheckpoint": { "stepIndex": 2, "checkpointId": "ckpt_9" },  // optional
  "editedFrom": 4,                            // optional — step of the upstream content edit
  "checkpointFallbackReplay": true,           // optional — this replay stands in for a failed checkpoint plan
  "policyVersions": { "quantizationVersion": 1, "solverPolicyVersion": 4,
                      "descriptorVersion": 1, "resolverVersion": 1, "signatureVersion": 1 },
  "targetStep": 6,
  "artifacts": { "tessellate": { "lod": "coarse", "includeEdges": true } },
  "ops": [ /* ordered op payloads — see §7.3 */ ]
}
```

- **Fencing (D4) — `workerEpoch` + `expectedBaseHash` ONLY.** The worker fences an
  `ExecutePlan` on its `workerEpoch` (must match the head epoch) and its
  `expectedBaseHash` (must equal the head `historyPrefixHash`); either mismatch ⇒
  `error.code = "PROTOCOL_ERROR"` (Rust reconciles via `GetWorkerHead`).
  `documentRevision` is a **Rust-owned advisory stamp (an edit counter) and is NEVER
  fenced** — the worker stores the plan's `documentRevision` in the prepared scratch
  and **adopts** it as its head `documentRevision` at `AcceptPrepared` (rather than
  incrementing a worker-owned accept counter). A post-edit regen legitimately carries
  a `documentRevision` ahead of the worker's last-accepted head, so rejecting on it
  would break every such regen.
- **From-0 plans are always base-valid (D5).** A **from-0 plan** — one with **no
  `baseCheckpoint`** AND `expectedBaseHash` == the empty-prefix anchor (`e3b0c442…`)
  — is ALWAYS base-valid: the worker **SKIPS the `expectedBaseHash` head-hash
  comparison**, builds the scratch from a **genuinely empty base** (no bodies, no
  partitions — discarding any prior head state), and on `AcceptPrepared` **REPLACES
  the head wholesale** (bodies, partitions, `historyPrefixHash` = the echoed last
  prefix token, adopted `documentRevision`, bumped `snapshotId`). Rationale:
  `expectedBaseHash` pins the base state a plan builds on; a from-0 plan's base IS
  empty by definition, so the precondition is satisfiable regardless of the head. V1
  is full-replay + wholesale-publish (the `RegenPlanner` always emits from-0 plans,
  and checkpoints are UNSUPPORTED — [§7.7](#77-checkpoints)); after the first
  `AcceptPrepared` the head token is nonzero, so without this rule every subsequent
  regen would fail the `expectedBaseHash` precondition. `workerEpoch` fencing and all
  `AcceptPrepared`/`DiscardPrepared` fencing are **unchanged**. **Incremental plans**
  (`expectedBaseHash` != the empty anchor, e.g. a checkpoint-accelerated regen) keep
  the **strict head-hash fence** exactly as above.
- **Hash provenance — Rust is the sole hash authority.** `expectedBaseHash` and
  every entry of `prefixHashes` are **opaque tokens minted by Rust**. Rust computes
  them from the **geometry-relevant canonical wire-op form** of each op — the
  sorted-key JSON of `{opId, opType, stepIndex, inputs, params, determinism}`,
  SHA-256 over the newline-joined lines, lowercase hex (the empty base is the
  SHA-256 anchor `e3b0c442…`). The form deliberately **excludes** record-level
  cosmetics (`name`, record `extra`, the `suppressed` flag) so a rename never
  invalidates a checkpoint while any geometry-affecting edit does. **The worker
  MUST store/compare/echo these tokens verbatim and MUST NOT recompute them** — it
  has no visibility into the Rust record shape and any independent computation
  would diverge.
- `expectedBaseHash`: the worker compares its restored/replayed base against this
  opaque token before executing; mismatch ⇒ `error.code = "PROTOCOL_ERROR"` (Rust
  reconciles). Precondition enforcement (migration plan defenses).
- `prefixHashes`: one opaque token **per executed op**, in `ops` order —
  `prefixHashes[i]` is the history-prefix token **after executing `ops[i]`**.
  Suppressed steps are not in `ops`, so this array is indexed by execution order,
  not timeline step index. On `PlanPrepared` the worker echoes the token for its
  **last executed op** (or `expectedBaseHash` when only the base is valid) as
  `historyPrefixHash`; Rust verifies that echo (mismatch ⇒ `PROTOCOL_ERROR`).
- `baseCheckpoint`: optional. When present it names the checkpoint a preceding
  [`RestoreCheckpoint`](#restorecheckpoint) installed into the worker's
  **restored-base slot** (kernel-hardening WP-H, 2026-09-05 — the slot is
  distinct from the head AND from the scratch; a restore no longer touches the
  head). The worker CONSUMES the field — the fourth fence case: `expectedBaseHash`
  is compared against the restored base's `historyPrefixHash` (not the head's),
  the scratch is cloned from that base, and `AcceptPrepared` then replaces the
  head wholesale as for a from-0 plan (D5), dropping the base. A plan that
  names a `checkpointId` the slot does not hold — or an EMPTY `checkpointId`,
  which binds nothing — ⇒ `PROTOCOL_ERROR` (Rust re-plans from 0 with
  `checkpointFallbackReplay`, the existing Invariant-7 fallback). A plan WITHOUT `baseCheckpoint` — from-0 or incremental against
  the head — DROPS any pending restored base before it is fenced, so an
  abandoned restore can never leak into a later plan. `DiscardPrepared` and a
  failed prepare leave the base in place (the next plan decides); `OpenSession`
  / `ResetSession` clear it. Before WP-H the worker ignored this field and a
  restore was installed into the LIVE head, which let an unfenced `Tessellate`
  or export serve rolled-back geometry between the restore and the plan
  (finding session-executor-2, measured red-first 2026-09-05).
- `ops`: the ordered op slice; each op is executed on the **exact snapshot
  produced by its predecessor** (Invariant 3).
- **`editedFrom` (OPTIONAL) — the edit-context declaration.** The timeline step
  index of the upstream **content edit** that triggered this regen. It carries no
  fencing, changes no geometry, and gates exactly one thing: the
  [§10](#10-resolution-ladder) descriptor-tie veto, which applies to refs owned by
  a step **strictly greater than** `editedFrom`. `> `, not `>= `: step
  `editedFrom` is the edited op itself and Rust re-stamped its refs as part of the
  edit, so they are fresh.
  **ABSENT means "no claim", and absence is the safe default.** Every `ToEnd(from)`
  regen claims its floor, unless its edit outdated nothing (below) — including **`from == 0`** (since resolverVersion 4,
  2026-09-02): a base-sketch or variable edit is exactly the edit class the
  descriptor-tie veto exists for, and it can only be expressed as a from-0 regen.
  Open-time replay, crash recovery, a worker-restart replay and the first build of
  a STEP file opened as a new document are NOT edits: Rust mints them as
  `RevertToEnd { from: 0 }`, which makes no claim of its own. (A STEP file inserted
  into an OPEN document is an ordinary append: `ToEnd(k)` with `k` the new
  `ImportStep` record, claiming `editedFrom: k`.) Since
  resolverVersion 6 removed the post-edit anchor-exact carve-out (§10), a claim on
  those lanes would refuse every anchor-decided descriptor tie in the document even
  though the geometry they rebuild is byte-identical to what every stored anchor was
  authored against. The lanes that make no claim of their own are therefore
  `RevertToEnd` (open, recovery, restart replay, new STEP document, undo, redo,
  rollback) and every `RegenToStep(k)` preview — they replay history the user did
  not just edit.
  **Exception — an edit that outdated nothing.** The floor stands for the operations
  above it that the edit outdated: those with an input not accepted (below) and those
  whose history is not the one last published in this session (for the steps of an
  inserted project, the one of its file). The plan claims from below the lowest of
  them, and nothing when it reaches operations above its floor and all are current. So
  a variable nothing uses, or the re-pick that answers a question after a suppression,
  refuses no other input. A plan that reaches no operation above its floor claims it.
  **Exception — an edit no accepted publish has covered.** When the regen of a
  content edit was cancelled, superseded or lost to a worker crash, the edit is
  still newer than every stored anchor. The next `ToEnd` or `RevertToEnd` plan
  then carries the lowest such floor as `editedFrom`, whatever queued it — a
  worker-restart replay and the undo of a DIFFERENT edit included. An undo that
  restores the accepted state drops that claim. `RegenToStep(k)` never carries it.
  **Exception — an op input nobody accepted on this history.** Op inputs ARE
  re-resolved by every replay, and a plan that claims nothing would bind one whose
  stored anchor is stale to the congruent twin now standing there. Rust therefore
  keeps the set of ACCEPTED inputs and trusts no other. The key is the operation, the
  unsuppressed records BELOW it and the reference itself (identity and anchor); an
  operation without a typed reference is one input. An input is accepted for its key
  when
  - its operation was built on that history (of a step that halted as `needsRepair`,
    the inputs the ladder did not report);
  - or it was authored on a published head that shows the input's body as that history
    leaves it. The head may lack records below the operation on which nothing it was
    built from stands, and may have the operation itself and records above it, but none
    of these may move the body (a `TransformBody` that is no copy, an `OffsetFace`).
    Every other record it was built from must still be there, unsuppressed and
    unchanged. So a pick made while an edit, an undo or a redo still waited for its
    publish is not accepted, and neither is one made while a Move below the operation
    was hidden. Before the first publish there is no head to contradict;
  - or the opened file, or the project file inserted into the document, does not mark
    it. The steps of an inserted project count only up to the first one that this
    document's variables make read differently.

  What a build writes back on a mated `PlaceComponent` is no part of the key: its
  `placement`, and a `targetAxis` and `targetSidedness` this session's build froze.

  Every plan, `RevertToEnd` and `RegenToStep` included, carries `editedFrom`
  ≤ `h − 1` for the lowest step `h ≥ 1` it reaches that has an input not accepted.
  If the plan halts at `h`, the lowered claim reaches no other op; an isolation pass
  that excludes `h` does not inherit it, and claims only for the steps it runs.
  No kind of edit is special: a removal, an insertion, a suppression, a roll-forward
  or an undo to an edit whose regen was overtaken leads to a history that is either
  accepted or not. A return to an accepted history finds no refusal. An edit of
  another parameter of `h`, or a re-pick of another of its inputs, accepts nothing; a
  re-picked input that is itself tied is then reported again until every refused
  input of `h` is decided. The price is that a removal of an UNRELATED record below a
  tied input asks for that input again, as an insertion or suppression does.
  A save writes the inputs not accepted on their record as `refusedInputs` (an array of
  `inputs[]` slots, empty for the operation as a whole; document only, never on the
  wire), whether or not the operation is shown and whether or not the edit was
  published, so a reopen keeps them. The accepted set itself is not saved: an undo
  after a reopen can ask once more. A claim of `0` is never combined with a checkpoint
  base: the `checkpointFallbackReplay` re-plan would drop it.
  **Not covered.** An input its operation was built WITH is accepted, whatever bound
  it. So one bound through a checkpoint's partition or OCCT history, and one refused
  by an op that still publishes (a `PlaceComponent` mate), are replayed on that
  history without a veto; a stale anchor can still decide a tie there.
  Anchors of persisted ELEMENTS that predate an upstream edit are tracked separately,
  per element, and resolve with the §7.5 `ResolveRefs` `editContext`; that flag does
  not protect op inputs. Before resolverVersion 4 `from == 0` was treated as absent; the
  worker MUST still tolerate absence.
  Rust owns this field entirely: it is the only side that knows *why* a regen was
  requested. The worker MUST tolerate its absence (pre-`resolverVersion`-2
  behaviour) and SHOULD treat a non-integer value as absent rather than as an
  error, per [§4](#4-json-encoding-rules).

- **`checkpointFallbackReplay` (OPTIONAL) — the replay-provenance declaration.**
  `true` iff this plan is a replay **substituted for a checkpoint plan that failed
  before its first `planStep`** — a restore that reported `restored:false`, a
  restore that reported drift, or a pre-step engine failure or crash. Rust's regen
  executor sets it on that fallback re-plan and **nowhere else**; absent (the
  default) means an ordinary regen, including an ordinary replay-from-0.
  It carries no fencing and changes no geometry. Since resolverVersion 6 it gates
  exactly one thing: the **clean-replay anchor reinforcement** of resolverVersion 5
  ([§10](#10-resolution-ladder)), which it switches OFF. Stored anchors are
  world-frozen at ref-authoring time; on this lane the basis they were frozen
  against is one the restore failed to reproduce, so an element sitting exactly on a
  stored anchor has NOT demonstrably "stayed put", and that must not lift a winner
  over the margin gate. It does not touch the resolverVersion 4 anchor-decisive
  tie-break (an exact descriptor tie with the pick on the winner and every rival at
  least 10× farther still binds when there is no edit claim).
  Before resolverVersion 6 the field gated the post-edit **anchor-exact carve-out**
  of the descriptor-tie veto. That carve-out no longer exists on ANY lane: under an
  `editedFrom` claim every descriptor tie is refused, with or without this field.
  **Why this cannot be derived worker-side.** The fallback re-plan and an ordinary
  replay-from-0 are byte-identical as plans: same empty `expectedBaseHash` anchor,
  same absent `baseCheckpoint`, same op list. Partition emptiness does not stand in
  for it either — under [D5](#72-regen) *every* from-0 plan clones an empty base, so
  that discriminator is true of every ordinary regen and degenerates to
  `editedFrom.is_some()`, which vetoes the ordinary edit lane. Only Rust knows the
  provenance, so only Rust may declare it.
  The worker MUST tolerate its absence and SHOULD treat a non-boolean value as
  absent rather than as an error, per [§4](#4-json-encoding-rules). It has an effect
  only for refs WITHOUT an edit claim, because `editedFrom` already disables the
  same reinforcement for the refs it covers. The two are independent fields and
  either may appear without the other. Rust drops an `editedFrom: 0` claim from this
  replay and keeps a claim `> 0`.

Per-step `event`s (`event:"planStep"`), one per executed step:

```json
{
  "stepIndex": 3,
  "bodyEvents": [ { "kind": "created", "bodyId": "body_3" },
                  { "kind": "modified", "bodyId": "body_1" } ],
  "elementMapDelta": { "added": [ /* {elementId, topoKey, kind, bodyId} */ ],
                       "removed": [ /* elementId */ ],
                       "relabeled": [ /* {elementId, topoKey, kind, bodyId} */ ] },
  "needsRepair": [ /* NeedsRepair payloads — §9 — STATE, not error */ ],
  "signatures": { "geometry": "aa11…", "bodyLifecycle": "bb22…", "referencedBinding": "cc33…" },
  "diagnostics": [ { "severity": "warning", "code": "…", "message": "…" },
                   { "severity": "error", "code": "GEOMETRY_INVALID", "message": "…",
                     "stage": "publication", "reasonCode": "PUBLICATION_TOO_MANY_SOLIDS" } ],
  "matePlacement": { "translate": [0, 0, 5], "rotate": { "center": [0,0,0], "axis": [0,0,1], "angleDeg": 0 } },
  "sketchPlacement": { "plane": { "origin": [0,0,25], "xAxis": [0,1,0], "yAxis": [-1,0,0], "normal": [0,0,1] },
                       "translationMm": 15.0, "rotationDeg": 0.0 }
}
```

- **`matePlacement` (OPTIONAL, Component Library P3 WP-3.1, spec §5.5).**
  Present ONLY on a `PlaceComponent` step whose `params.mate` resolved
  `AutoBind` through the ladder AND the recomputed seat moved beyond the
  worker's pinned reseat epsilon (`ComponentOp.cpp`'s
  `kMateReseatTranslationEpsilonMm`/`kMateReseatRotationEpsilonDeg`) —
  absent on every other step, keeping the pre-WP-3.1 wire byte-identical.
  Same `FrozenPlacement` shape as `PlaceComponentParams.placement`
  (`{translate, rotate:{center, axis, angleDeg}}`). Rust persists this as a
  DERIVED, no-undo writeback of that record's `placement` field (mirrors
  `sync_record_outputs`) — it is never itself a fencing input, and a mate
  that resolves `NeedsRepair` (target vanished/ambiguous) never populates
  this field; the component publishes at its last frozen `placement`
  instead, per the "never drop it, never silently move it" rule.
- **`mateResolved` (OPTIONAL, kernel-hardening WP-I, 2026-09-04).** Present on a
  `PlaceComponent` step whose `params.mate` resolved `AutoBind` against a
  CYLINDRICAL target (`kind` `concentric` / `concentricAndCoincident`), on every
  such step — independent of whether the seat moved:
  `{ "axis": [0, 0, 1], "sidedness": "hole" }`. `axis` is the resolved target's
  parametric axis (§7.5 `ClassifyElement` `frame.axis`, unit, world — a cylinder
  face's, or a circular edge's); `sidedness`
  is the §7.5 value, or absent when it could not be measured. Emitted
  INDEPENDENTLY of `matePlacement` (which appears only when the seat moved). Rust
  ADOPTS both into the record's `mate.targetAxis` / `mate.targetSidedness` ONCE,
  only when the record carries NO `targetAxis` (a document authored before this
  build; a record that has `targetAxis` but no `targetSidedness` is left alone),
  as a derived writeback through the same path as `matePlacement`. Because
  `params` is part of the canonical planner line, the adoption MOVES that op's
  planner hash and every prefix hash after it; it therefore commits inside the
  same `finish_regen` that recomputes the prefix hashes, exactly as the
  `matePlacement` writeback of `placement` already does, so the next
  `expectedBaseHash` fence sees no drift. Rust reports the adoption with the
  RUST-SIDE (non-wire) `info` diagnostic `MATE_AXIS_ADOPTED` on the projection —
  the one freezing path for every mate (a new placement's first regen, or a
  pre-WP-I record's first regen under this build). A record that already
  carries `targetAxis` is never rewritten by regen; only the §9 repair re-freezes
  it. Absent on planar targets and on every step that is not a `PlaceComponent`
  with a resolved mate. For a document that carries such a mate the `planStep`
  payload of that step therefore changes shape under this build (one added
  optional key); for every other document the wire is byte-identical.
- **`sketchPlacement` (OPTIONAL, UX-2026-09-14 WP-1, 2026-09-15).** Present ONLY on
  a `Sketch` step whose [`params.hostFace`](#73-op-payload-schemas-vertical-slice)
  RESOLVED **and** whose re-seated frame differs from the AUTHORED one. The
  comparison is **EXACT** — any differing frame component at all, with no deadband:
  a positive deadband would leave a sketch behind on a sub-epsilon plane
  displacement, and a `0.009°` tilt at radius `10000 mm` moves a point `1.57 mm`.
  Absent on a world/datum sketch, on a record with no `hostFace`, on a resolved host
  that did not move, and on a host that fell to `needsRepair` — in the last two
  cases the AUTHORED frame is the effective frame, which is NOT the same statement
  as "retain the previously derived one".

  ```json
  { "plane": { "origin": [0,0,25], "xAxis": [0,1,0], "yAxis": [-1,0,0], "normal": [0,0,1] },
    "translationMm": 15.0, "rotationDeg": 0.0 }
  ```

  `plane` is the complete re-seated basis (world mm, Z-up, right-handed).
  `translationMm` is `‖o₁ − o₀‖` and `rotationDeg` the WHOLE-FRAME rotation
  `atan2(‖(Q₃₂−Q₂₃, Q₁₃−Q₃₁, Q₂₁−Q₁₂)‖/2, (tr Q − 1)/2)` with `Q = B₁B₀ᵀ` — both
  REPORTING values, neither a gate. Rust adopts `plane` as **derived document
  state** (`Sketch.resolved_plane`), never into the timeline record's `plane`,
  which stays the authored frame: no planner or prefix hash moves, and undoing the
  host edit returns the sketch to its authored frame with no stale intermediate.
  A `Superseded` regen discards it.
- **Sketch re-seat diagnostics (UX-2026-09-14 WP-1).** Two WORKER-emitted `info`
  entries ride the same step at `stage: "sketch"` — worker-emitted, unlike the
  Rust-side `MATE_AXIS_ADOPTED` above, because the worker alone knows the frame
  moved: `SKETCH_HOST_RESEATED` (`evidence: {translationMm, rotationDeg,
  significant}`, emitted with every `sketchPlacement`) and
  `SKETCH_HOST_NORMAL_REVERSED` (`evidence: {normal}`). `significant` is the
  `1e−3 mm` / `0.01°` verdict and is EVIDENCE ONLY — it gates nothing.

  There is no third, "tracked but unresolved" diagnostic. EVERY `hostFace` that
  cannot be re-seated raises its §9 item and the step becomes `needsRepair` — see
  the §7.3 `hostFace` entry.

`diagnostics[]` is additive structured evidence. Required fields are
`severity` (`"info" | "warning" | "error"`), `code` (≤128 bytes), and
`message` (≤4096 bytes). Optional `stage` is ≤64 bytes. Optional `reasonCode` is
≤64 bytes and SCREAMING_SNAKE (see the table below). Optional `evidence` is a
JSON object whose encoded size is ≤64 KiB; producers also bound every contained
array. Readers ignore and log malformed diagnostic entries or optional fields;
malformed diagnostics never invalidate an otherwise valid frame. At most 64
diagnostics are consumed per carrier.

Named `warning` codes a `planStep` may carry (additive; a reader treats an
unknown code as an opaque warning):

| code | meaning |
|---|---|
| `REGION_REBOUND_BY_ANCHOR` | the op's stored `regionId` matched no cell after an edit moved a crossing; the op bound the unique cell containing `regionAnchor` instead (§7.3 "Region anchor"). `stage` is `"profile"`. Evidence `{ "region": { "from": "<stale regionId>", "to": "<bound regionId>", "anchor": [u, v] } }`. The params are unchanged; the warning repeats on every regen until the user re-picks. |
| `PROFILE_CURVES_POLYGONIZED` | a LEGACY profile (no `regionIdentityVersion`) contains curved entities whose boundary the legacy face builder replaces by straight chords. The geometry is frozen and unchanged; the warning only makes the approximation visible (a stadium of two R5 arcs is about 0.3% short of its analytic volume). `stage` is `"profile"`. Evidence `{ "entityIds": ["<sketch entity id>", …] }`. Identity versions 2 and 3 build exact curves and never emit it. |
| `SKETCH_ENTITY_DEGENERATE` | an entity that is zero-length TO THE DETECTOR'S GRAPH — shorter (or a smaller radius) than the entity-degeneracy floor, 1e-6 mm, so its endpoints would collapse into one node and it can carry no edge — is dropped and detection continues instead of refusing the whole graph. That floor is NOT the tolerance at which two DIFFERENT entities' endpoints merge into one graph node (and so at which a gap closes): on the V2/V3 exact-fragment path that is scale-relative, sketch extent × 1e-7 clamped to [1e-7, 1e-4] mm; on the legacy (V1) path it is a fixed 1e-4 mm, so e.g. a 1e-5 mm gap closes there while a 1e-3 mm gap stays open (kernel audit 2026-11-11 #24 — terminology only, behaviour unchanged). NOT the authoring resolution: a 0.0005 mm edge is real boundary (dropping it deleted a hole from a region — adversarial review 2026-09-03). The message carries the measured length/radius and the tolerance. Emitted on the exact-fragment (V2/V3) path only; V1 profiles never emit it. `stage` is `"profile"`. Evidence `{ "entityId": "<wire entity id>" }` (the WIRE id space). The step still succeeds. Reaches the wire on the modeling path (`planStep` of the op that built the profile) and, since WP-S1 (2026-09-09), on the `SketchRegions` result's own OPTIONAL `diagnostics` array ([§7.4](#74-sketch-solver-lane)) — so a dropped degenerate entity is now visible in sketch mode too. Both channels are omission-legal; a consumer that sees neither is not entitled to assume nothing was dropped. |
| `FILLET_BLEND_APPROXIMATED` | an approximated (walked) fillet blend published inside its fit bound + radius-relative section budget (kernel-hardening WP-G, 2026-09-06; §7.3 Fillet "Two blend classes"). `stage` is `"publication"`. Evidence is the `blendEvidence` object with the failure path's existing keys — `maximumSectionRadiusError`, `allowedSectionRadiusError`, `maximumTangencyRadians`, `allowedTangencyRadians` — plus `blendSurfaceClass`, `approximationTolerance`, `maxContourVertexValence` and the two counts `approximatedContours`, `approximatedBlendFaces`; ONE vocabulary, no aliases; emitted ONCE per step. The op published; the warning repeats on every regen because the geometry is what it is. |
| `FILLET_OVERFLOW_TRIMMED` | an opted-in (`overflow: "auto"`) Fillet whose native build failed was published by the overflow builder (2026-11-01; §7.3 Fillet `overflow`). Severity `warning`, `stage` `"publication"`. Evidence `{ "overflowKind": "cliff", "consumedFace": "f:<ordinal>", "survivingSupport": "f:<ordinal>", "setback", "analyticRemovedVolume", "measuredRemovedVolume" }`. `consumedFace` and `survivingSupport` are PRE-op snapshot ordinals (the face map of the body BEFORE this op, not of the result). |
| `CHAMFER_OVERFLOW_TRIMMED` | the Chamfer counterpart of `FILLET_OVERFLOW_TRIMMED`; `overflowKind` is `"extendedPlane"`. Same severity, stage and evidence. |
| `EDGE_OP_OVERFLOW_UNSUPPORTED` | an opted-in Fillet/Chamfer failed natively and the overflow builder refused (2026-11-01). Severity `error`, `stage` `"overflow"`; `reasonCode` is one of `OVERFLOW_UNSUPPORTED_MODE`, `OVERFLOW_INPUT_INVALID`, `OVERFLOW_NOT_ISOLATED`, `OVERFLOW_INVALID_VALUE`, `OVERFLOW_NON_PLANAR_SUPPORT`, `OVERFLOW_DIHEDRAL_OUT_OF_RANGE`, `OVERFLOW_CAP_NOT_PERPENDICULAR`, `OVERFLOW_NOT_PRISMATIC`, `OVERFLOW_NOT_OVERFLOWING`, `OVERFLOW_BOTH_SUPPORTS_CONSUMED`, `OVERFLOW_AMBIGUOUS`, `OVERFLOW_BOOLEAN_FAILED`, `OVERFLOW_TOOL_TOUCHED_BODY`, `OVERFLOW_VOLUME_MISMATCH`, `OVERFLOW_PUBLICATION_REFUSED`, `OVERFLOW_REMNANT`; `message` is the kernel's text. The step still fails with the native error code and message; the native error diagnostics stay FIRST and this diagnostic is APPENDED after them. `OVERFLOW_INPUT_INVALID` means the pre-op body failed the TierB single-solid audit (the overflow path never publishes from an invalid input); `OVERFLOW_REMNANT` also covers a chamfer distance within authoring resolution of the consumed face width (never snapped). |
| `ARTIFACT_TESSELLATE_FAILED` | the plan prepared but the `artifacts.tessellate` attachment for this step threw (kernel-hardening WP-H, 2026-09-05): the step is `Ok`, the scratch is stored, and the mesh is simply not attached — Rust treats it as "not cached" and fetches it through `Tessellate` later. `stage` is `"artifact"`; the message carries the kernel's text. Before WP-H an artifact failure failed the whole prepared plan. |

**`diagnostics[].reasonCode` — the machine-readable publication-refusal reason.**
`code` answers *which taxonomy bucket*; `reasonCode` answers *which policy branch
refused*. It is a SIBLING of `code`, never a replacement: `code` stays the closed
§8 value (`GEOMETRY_INVALID` on a generic publication refusal; a NAMED recoverable
refusal such as `MIRROR_DISJOINT_RESULT` / `PATTERN_DISJOINT_RESULT` keeps its own
`code` with top-level `OP_FAILED` and still carries the `reasonCode` + evidence that
explain it), so a reader may route on the reason without the top-level error enum
ever growing a member it cannot parse. Absent means "this producer made no claim", never "no reason exists" — a
reader MUST NOT infer anything from the absence and MUST NOT parse `message` as a
substitute. Unknown values are forward compatibility, not errors: a reader that
does not recognise a `reasonCode` treats the diagnostic exactly as it would with
the field missing. The values below are 1:1 with the branches of the worker's
`evaluate_publication_policy`; each ships with top-level `GEOMETRY_INVALID` unless
the op re-labels the refusal by name (the recoverable disjoint-result codes above),
in which case the `reasonCode` is unchanged and only `code`/top-level differ.
Op-specific reason codes exist OUTSIDE that policy set and are catalogued in
their op's §7.3 prose: Fillet's `FILLET_RADIUS_INVALID`, `FILLET_CONTOUR_INVALID`,
`FILLET_INVALID_RESULT`, `FILLET_SEMANTIC_CHECK_FAILED`, `FILLET_BLEND_TOO_COARSE`
(WP-G) and Chamfer's `CHAMFER_INVALID_RESULT` (WP-G); they ride the same
`reasonCode` slot with the same reader rules. A verb outside §7.3 may own a set too:
the sketch profile refusals `SKETCH_PROFILE_OVERLAPPING_CURVES`,
`SKETCH_PROFILE_DISCONTINUOUS`, `SKETCH_PROFILE_LIMIT_EXCEEDED`,
`SKETCH_PROFILE_REFINEMENT_FAILED` and `SKETCH_PROFILE_GRAPH_BUILD_FAILED` are
catalogued under `SketchRegions` in [§7.4](#74-sketch-solver-lane) (WP-S1) — look
there, not here, for the codes a solver-lane verb can send.

| `reasonCode` | Refused because |
|---|---|
| `PUBLICATION_NULL_SHAPE` | the operation produced a null shape |
| `PUBLICATION_AUDIT_ERROR` | the shape audit itself failed (the kernel raised while measuring) |
| `PUBLICATION_BREP_INVALID` | B-Rep validity is required and the result is not valid |
| `PUBLICATION_NO_STRUCTURE_EVIDENCE` | a structural policy applies but no structural evidence was collected |
| `PUBLICATION_UNSUPPORTED_TOP_LEVEL` | the top-level shape is not a solid / compsolid / compound |
| `PUBLICATION_STRAY_TOPOLOGY` | topology sits outside the solid payload (a shell/face/wire/edge/vertex beside the solids) |
| `PUBLICATION_TOO_FEW_SOLIDS` | fewer solids than the policy's minimum |
| `PUBLICATION_TOO_MANY_SOLIDS` | more solids than the policy's maximum |
| `PUBLICATION_NOT_SINGLE_SOLID` | a single-Body policy but not exactly one connected solid |
| `PUBLICATION_NON_POSITIVE_VOLUME` | volume is unmeasured, non-finite, or ≤ 0 |
| `PUBLICATION_TOLERANCE_UNKNOWN` | B-Rep tolerances are unmeasured or not finite |
| `PUBLICATION_TOLERANCE_BUDGET` | measured tolerance exceeded the operation's tolerance ceiling |
| `PUBLICATION_OPEN_MANIFOLD` | closed-manifold validation failed (open or non-manifold edge use); evidence is collected PER SOLID, so children of a legitimate split that merely touch along an edge do not trip it |
| `PUBLICATION_SELF_INTERFERENCE` | Tier B self-interference validation failed or was not run |

**Commit tier (kernel-hardening WP-E, 2026-09-02).** Every op that PUBLISHES
NEW committed geometry validates it at **Tier B** — closed manifold, sliver
bound, BOP self-interference: `Extrude` and `Revolve` NewBody (previously Tier
A), every boolean result (`Boolean`, the Extrude/Revolve boolean tails, `Hole`,
fused `MirrorBody`, fused Pattern), `Fillet`, `Chamfer`, `Shell`, `OffsetFace`,
`Gear`, and `PlaceComponent` for the `embedded` / `document` / `profile` source
kinds (geometry the worker did not build). `ImportStep` is the recorded
exception: an imported solid is admitted by the import health policy (§7.3
`ImportStep`, BRepCheck + heal), not by Tier B — closing that gap is the owed
"Tier B evidence at `classify_solids`" item. Tier A is retained, by ruling, where the result is an ISOMETRY of an
already-published body — `TransformBody` (copy or move), unfused `MirrorBody`,
unfused Pattern V2 children — because closed-manifold, BRepCheck and
self-interference are invariant under a rigid motion and the pass would only
re-pay its cost (minutes for a threaded fastener); and for `PlaceComponent`
`generator` sources (in-repo deterministic geometry with exact-volume tests; the
BOP self-interference pass on a modeled helical thread face measured > 5 min per
placement). `PreviewOp` downgrades every Tier B site to Tier A, and the Tier B
self-interference pass is interruptible at every Tier B publication site listed
above (a `cancel` frame mid-check ends the op as `CANCELLED`, never as a verdict)
— with ONE recorded exception: `Fillet`'s audit runs inside the fillet kernel
(`FilletBuilder`), where it is neither preview-downgraded nor cancellable; the
cancel token gates only between fillet phases. The standalone
Boolean, the Revolve boolean tail and Hole now carry the same tolerance ceiling
Extrude's boolean applies (`max(authoring resolution, 2 × input tolerance +
1e-6)`). Every boolean the worker runs against committed or head geometry — the
op-lane `checked_boolean` and the auxiliary fuses/commons staged through
`stage_boolean`, `PrepareOffsetFace`'s commons, `ExportGeometry`'s `union` fuse —
runs `SetNonDestructive(true)`: a failed, cancelled or previewed boolean never
raises the tolerances of the argument shapes it shares with the live head. The
sliver-face width floor is now `max(microEdgeLength, authoringResolution / 100)`
where `microEdgeLength = 2 × max(Confusion, |coordinate| × 1e-14)`, i.e. 1e-5 mm
for any part smaller than ~1e9 mm.

`PUBLICATION_SLIVER_FACE` IS reachable: every Tier B single-solid policy sets
`max_sliver_face_count = 0` (WP1-G4), and since the 2026-09-02 commit-tier change
every publication of NEW geometry listed above is evaluated at Tier B, so a face
whose width (2·area/perimeter) is below the 1e-5 mm floor refuses by that code.
IMPLEMENTED BEHIND A DISABLED BOUND, and therefore **not emitted today**:
`PUBLICATION_MICRO_EDGE`. Its bound (`max_micro_edge_count`) stays DISABLED in
every operation's policy until a characterized dirty-import fixture exists (the
micro rule is tolerance-relative and a healed import may legally carry a 1.0 mm
edge tolerance). `PUBLICATION_MICRO_TOPOLOGY_UNKNOWN` is the missing-evidence
refusal: with a bound enabled, unmeasured micro topology REFUSES rather than
passes. The evidence for all three (`microEdgeCount`, `sliverFaceCount`,
`degenerateEdgeCount`, `minimumEdgeLength`, `minimumFaceWidth`,
`microTopologyChecked`) is collected at every tier. A reader MUST treat all three
codes like any other `reasonCode`.

- `elementMapDelta.added` / `.relabeled` entries carry a **REQUIRED `bodyId`**:
  `{ elementId, topoKey, kind, bodyId }`. A single step can create/modify several
  bodies, so each element names its owning body **explicitly** — Rust folds the
  partition from this field. (Without it Rust would have to guess the body, which
  mis-partitioned elements when one step produced two bodies.) `bodyId` is the
  partition the element currently maps to; an element's *identity* (`elementId`)
  never changes because geometry changed (Invariant 1) — only its `bodyId`/`topoKey`
  moves across split/merge.
- **`bodyEvents` NewBody id minting + adoption (D1).** A `{ "kind": "created" }`
  event's `bodyId` is **worker-minted deterministic** `body_<opId>` — `<opId>` is
  the Rust-minted op record id of the step that produced the body, so the id is a
  pure function of the (Rust-owned) plan and replay is stable across worker
  processes. Rust **adopts** each `created` id: at `AcceptPrepared` it validates the
  `body_` prefix, that `<opId>` is a **known op in the plan**, and **uniqueness**
  (no collision with a session body or a duplicate earlier in the same plan); a
  malformed or colliding id **rejects** the prepared plan (the worker's terminal is
  treated as `PROTOCOL_ERROR`, the scratch is **discarded, never published**).
  `modified`/`deleted` events reference bodies that already exist. A **boolean split**
  (a boolean-mode op — Boolean, or boolean-mode Extrude/Revolve — whose **Cut or
  Intersect** result is **multi-solid**, i.e. bisects a body; an **Add/Union** never
  splits a single-solid target — a fuse whose tool does not touch the target is a
  NAMED refusal, see §7.3 "Boolean result policy". The one exception is a target
  that is ALREADY a multi-solid aggregate (only legacy replay produces one, e.g. an
  unfused legacy Pattern): a fuse keeps the untouched solids, so its result stays
  multi-solid and is published as a split like any other, deleting the aggregate's
  id) **deletes the
  parent** (a `deleted` event) and mints ordered split children `body_<opId>:<k>`, each
  emitted as its **own `created` event** and adopted + fenced under the **same** D1
  rules above (the `body_` prefix + `<opId>` a known plan op, the `:<k>` ordinals
  contiguous from 0, ids unique — else the plan is rejected). A **single-solid**
  boolean result instead emits a `modified` on the surviving target (its `BodyId`
  preserved). Closed-manifold evidence for a multi-solid result is measured per
  solid (each child must be closed on its own); an edge shared between two children
  is not a non-manifold use. The `:<k>` rule is **generic**: ANY op whose result is N > 1
  deterministically-ordered bodies mints `body_<opId>:<k>` children under these
  same adoption rules — a boolean split is today's only producer, but the naming
  contract does not assume a `deleted` parent accompanies the `created` children
  (an op may create N children ex nihilo). The ordinal domain is **unbounded**
  (adoption fences contiguity-from-0 and uniqueness, never a maximum). See the
  2026-07-19 (M5a) and 2026-07-22 (Revolve parity) changelog
  entries for the shipped derived-uuid representation + interner. This is a normative
  refinement of the §2 `BodyId` "Rust-minted" note: for NewBody and split children the
  worker mints and Rust adopts+fences, rather than Rust pre-minting (split/merge body
  counts are unknowable before OCCT executes, so pre-minting could never cover them
  anyway).
- **`bodyEvents[].health` — OPTIONAL admission state.** Valid only on `created` or
  `modified`; values are `healthy` and `quarantined`. Absence means `healthy` for
  backward compatibility. A quarantined body remains in the body registry and is
  tessellated/exportable, but every modeling operation that names it (as a whole
  body or through a sub-element ref) returns top-level `OP_FAILED` with diagnostic
  `QUARANTINED_MODELING_INPUT`. Rust persists the state in `BodyMeta.health` only
  when quarantined, so existing healthy documents remain byte-identical.
- **`bodyEvents[].rankKey` — OPTIONAL identity-tripwire evidence (VF-B6).** An op
  whose child ordinals are a **geometric rank** MAY attach, to each `created` (and
  the single-solid `modified` that op would otherwise have produced), the exact key
  it ranked that solid by:

  ```json
  { "kind": "created", "bodyId": "body_op4:0",
    "rankKey": [7500000000, -10000000, 7500000, 12500000, 6] }
  ```

  Normative form: a **5-element array of signed integers**,
  `[volume, centroidX, centroidY, centroidZ, faceCount]`, where the first four are
  quantized as `llround(value * 1e6)` (the §10 `quantizationVersion = 1` step) over
  `BRepGProp::VolumeProperties` mass + centre of mass, and `faceCount` is the exact
  face count. Ordinals are assigned by a **stable sort on the lexicographic order of
  this tuple**, ascending — so `rankKey` is not a description of the child, it *is*
  the reason the child got ordinal `k`.

  The field is **diagnostic/identity evidence, consumed by Rust**, and carries no
  execution semantics: the worker never reads it back, and it is deliberately NOT
  folded into the §12 `bodyLifecycle` signature (that signature pins the ordered
  create/modify/delete lineage; folding a geometric measurement into it would make
  every dimensional edit look like a lifecycle change).

  **Absence means "no claim", never "no key".** A producer whose ordinals come from
  *lineage* rather than geometry MUST omit it — `TransformBody`'s copy path (ordinal
  = the caller's target-list index) and `ImportStep` (ordinal = the position in the
  content-addressed source blob, which no parametric edit can permute) both omit it
  today. Rust MUST tolerate the omission by skipping its tripwire for that body, and
  MUST NOT infer anything from a missing key.

  *Why Rust needs it:* `body_<opId>:<k>` is stable in NAME but its `k` is a
  **geometric rank, not lineage**. A parametric edit that makes two split pieces
  cross in that rank order silently re-points `:0` at a different solid, and every
  downstream reference then re-resolves *cleanly* to the wrong body. Publishing the
  rank key lets Rust detect the permutation and raise a deterministic `NeedsRepair`
  (§9 `ordinal-permutation`) instead of binding silently.

Terminal resp — `PlanPrepared`:

```json
// result
{
  "planPrepared": true,
  "preparedSnapshotId": 5013,
  "lastValidStep": 6,          // = targetStep on full success; < targetStep if stopped early
  "stoppedReason": "completed", // "completed" | "opFailed" | "needsRepair"
  "perStepResults": [
    { "stepIndex": 0, "status": "ok",          "bodyIds": ["body_3"] },
    { "stepIndex": 1, "status": "ok",          "bodyIds": ["body_3"] },
    { "stepIndex": 6, "status": "needsRepair", "refCount": 1 },
    { "stepIndex": 7, "status": "opFailed", "message": "Fillet failed",
      "diagnostics": [
        { "severity": "error", "code": "FILLET_WALKING_FAILED",
          "message": "Fillet failed", "stage": "build", "evidence": {} }
      ] }
    // A publication refusal takes the same row shape, with the reason attached:
    // { "stepIndex": 7, "status": "opFailed", "message": "Chamfer produced too many solids",
    //   "diagnostics": [ { "severity": "error", "code": "GEOMETRY_INVALID",
    //                      "reasonCode": "PUBLICATION_TOO_MANY_SOLIDS",
    //                      "message": "Chamfer produced too many solids",
    //                      "stage": "publication", "evidence": { "solidCount": 2 } } ] }
  ],
  "historyPrefixHash": "9c4d…",

  // OPTIONAL — present iff req.args carried `artifacts.tessellate` (see below).
  "artifacts": {
    "tessellate": {
      "meshes": [
        { "bodyId": "body_3", "format": "MESH1", "bin": "mesh:body_3",
          "lod": "coarse", "totalBytes": 4096, "triangleCount": 12,
          "sha256": "…", "snapshotId": 5013 }
      ]
    }
  }
}
// bin: [ { "name": "mesh:body_3", "off": 0, "len": 4096 } ]
```

All terminal fields above are mandatory and strictly typed. `perStepResults` is
the unique, ordered prefix of the requested `ops[].stepIndex` sequence; indices
may not be missing, duplicated, reordered, or invented. `completed` reaches the
last requested step and contains only `ok` rows. `opFailed`/`needsRepair` ends in
exactly one matching terminal row, and `lastValidStep` names the immediately
preceding `ok` row (or is `null`). Rust MUST discard scratch and return
`PROTOCOL_ERROR` before `AcceptPrepared` when any stream/terminal consistency
rule fails. Unknown status or stopped-reason values are never compatibility
defaults.

**The mate carve-out.** A per-step `ok` row means *this step published geometry*,
not *this step has nothing left to repair*. A published step MAY carry a non-empty
`planStep.needsRepair[]` when — and only when — every entry names a **mate**
(`PlaceComponent.mate`), never a topological input the step consumed to build its
shape. This is the one place the two are separable: a component's geometry does not
depend on its mate, so a mate that cannot re-seat leaves a perfectly valid body
sitting at its frozen placement. Failing the step there would destroy geometry to
report a *placement* problem, and truncating the stream would take every later step
with it; publishing with `needsRepair[]` hands the user the same repair affordance a
stopped stream would, and keeps the model. `stoppedReason: "completed"` is therefore
compatible with repair state on an `ok` row, and Rust's stream validation accepts it
by design — an `ok` row whose `needsRepair[]` named a topological input would be a
worker defect, not a variant of this rule.

The prepared snapshot is held in scratch, NOT published. `preparedSnapshotId`
becomes live only after `AcceptPrepared`.

- **`artifacts.tessellate` (OPTIONAL) — the prepare's inline meshes.** When the
  request carried an `artifacts.tessellate` rider, the worker tessellates **every
  body in the prepared scratch** and returns one §7.6-shaped mesh handle per body,
  with the MESH1 bytes appended to *this* `resp`'s binary tail and addressed by the
  handle's `bin` section name. `snapshotId` is the prepare's `preparedSnapshotId`.
  Emitting it is what makes a regen tessellate each body **once** instead of twice
  (prepare, then a separate `Tessellate` pull per body for the viewport).
- **ABSENT on the idempotent cached re-return.** Re-sending the same `jobId` while
  the prepare is still held returns the cached `PlanPrepared` JSON, which carries
  **no** `artifacts` key — the bytes rode the original `resp`'s tail only, and a
  cached result referencing `mesh:*` sections that are not in *this* frame would
  dangle. Readers MUST tolerate the absence.
- **Readers MUST treat this as a cache, never as geometry authority (Invariant 7).**
  A missing, truncated, or failing-verification handle degrades to a `Tessellate`
  pull for that body and MUST NOT fail the plan. In particular a reader MUST verify
  `totalBytes` + `sha256` and the MESH1 header before using a blob, MUST check the
  handle's `snapshotId` against `preparedSnapshotId`, and MUST cap total ingest.
  Rust does exactly this (`worker::wire::parse_plan_artifact_meshes`): a malformed
  handle is warned and skipped individually; an invalid section table drops the
  whole artifact set; both leave the plan a normal success.
- **Transport limit.** A prepared mesh is inlined only when that blob fits the
  advertised `chunkSize` and the response aggregate fits `initialBulkCredit`.
  Bodies that do not fit are omitted from this cache; Rust uses the existing
  chunked `Tessellate` pull.

#### AcceptPrepared
Publishes the prepared scratch snapshot into the active session atomically. The
worker re-fences **`workerEpoch` ONLY** (a restart between prepare and accept bumps
the epoch — Rust catches that here); `documentRevision` is not fenced. On publish the
worker **adopts the accepted plan's `documentRevision`** (the value carried in the
originating `ExecutePlan`, held in the scratch) as its head `documentRevision` —
**not** a worker-owned `+1` accept counter (D4). The result echoes the adopted head
revision.

```json
// req.args  (documentRevision = the plan's Rust-owned edit counter)
{ "jobId": 88, "documentRevision": 17, "workerEpoch": 3 }
// result  (head ADOPTS the plan's documentRevision — echoes 17, not 18)
{ "accepted": true, "snapshotId": 5013, "documentRevision": 17 }
```

#### DiscardPrepared
Drops the scratch job state; session unchanged.

```json
// req.args
{ "jobId": 88 }
// result
{ "discarded": true }
```

- **Rust-side guarantee (kernel-hardening WP-H, 2026-09-05):** a prepared regen
  whose driver is DROPPED before it reaches `AcceptPrepared`/`DiscardPrepared`
  (a cancelled task, a superseded edit, a panic) issues `DiscardPrepared` from a
  detached task, so a scratch is never stranded and the next `ExecutePlan` is
  never refused for it. **Worker-side, the late-cancel rule:** a `cancel`
  observed after the last step ran but before the scratch is stored ends the
  plan with the EXISTING cancelled terminal — an error `resp` `ok:false`,
  `error.code "CANCELLED"`, no `planPrepared` key — and NOTHING stored (before
  WP-H the scratch was stored behind an `ok:true` terminal and every later
  `ExecutePlan` refused until restart — finding session-executor-4).

#### Double-`ExecutePlan` while prepared (idempotency rule)

A worker holds **at most one** prepared scratch job at a time. When an
`ExecutePlan` arrives while a job is already prepared (awaiting
`AcceptPrepared`/`DiscardPrepared`):

- **Same `jobId`** — the request is a **retransmit** (Rust job ids are idempotent).
  The worker MUST NOT re-execute; it replies with the **cached `PlanPrepared`** for
  that job (byte-identical `preparedSnapshotId`/`historyPrefixHash`/`perStepResults`).
- **Different `jobId`** — a second plan cannot prepare over an outstanding one. The
  worker replies `error.code = "PROTOCOL_ERROR"` with
  `detail = { "preparedJobId": <held>, "requestedJobId": <new> }` and leaves the
  held prepared job untouched. Rust must `AcceptPrepared`/`DiscardPrepared` the
  outstanding job before sending a new plan.

### 7.3 Op payload schemas (vertical slice)

Each op in `ExecutePlan.ops` is:

```json
{
  "opType": "Extrude",
  "opId": "op_5",
  "inputs": [ /* semantic refs — see below */ ],
  "params": { /* opType-specific */ },
  "determinism": {
    "parallel": false,
    "occtOptions": { "fuzzyValue": 0.0, "useOBB": false },
    "tolerancePolicyHash": "b2c9…"
  }
}
```

`opType` ∈ `Sketch` | `Extrude` | `Revolve` | `Fillet` | `Chamfer` | `Boolean`
| `Shell` | `LinearPattern` | `CircularPattern` | `MirrorBody` | `ImportStep`
| `TransformBody` | `Hole` | `OffsetFace` | `PlaceComponent` | `DetachComponent`
| `Gear` | `Loft` | `Sweep`
(the M6a breadth ops, the 2026-08-02 `ImportStep`/`TransformBody`, the
Component Library ops, and the 2026-08-14 `Gear` generator extend the original
vertical slice — see the [Changelog](#14-changelog)).
`Loft` and `Sweep` support only their bounded solid NewBody contracts below;
unsupported modes refuse with **`UNSUPPORTED`** ([§8](#8-error-taxonomy)). Values
keep OneCAD-CPP `operationTypeName` spelling (PascalCase). Spec §3.2/§3.3's
`SetComponentParams`/`ReplaceComponent` are NOT `opType` values at all — both
are in-place edits of `PlaceComponent`'s own params at the Rust layer (see
`DetachComponent`'s entry below for why only it earned a real `opType`).

**Scalar / dimension fields.** Every dimensional param (`distance`, `radius`,
`angleDeg`, `thickness`, `spacing`, …) is a **scalar**: it MAY be either a bare
JSON number (`"distance": 25.0`, as the examples below spell it for brevity) **or
a `{ "value": <number>, "expr"?: <string> }` object** (`expr` = an OPAQUE
expression string owned and evaluated by the Rust core — arithmetic, variable
references and unit suffixes as of 2026-09-01; it was a bare V1 variable name
before). Readers — this worker AND the Rust core — MUST accept both forms; **the
worker MUST ignore `expr`** (it never reads it — the evaluated `value` is the
regen input), and as of 2026-09-01 the Rust core **strips `expr` before lowering**,
so an `ExecutePlan` op authored by the core arrives here as `{ "value": … }` with
no `expr` at all; hand-authored/legacy payloads may carry a bare number or an
`expr`, and both remain legal. `expr` is likewise excluded from the planner hash
(Rust remains the sole hash authority). `NaN`/`±Infinity` are rejected either way ([§4](#4-json-encoding-rules)).

**Semantic reference** (`inputs[]` element) — the topological input to an op,
carried as evidence + identity so the resolution ladder can rebind after edits
(Invariant 2/3):

```json
{
  "primary": { "bodyId": "body_1", "elementId": "el_…4a1", "kind": "face" },
  "intent":  { "version": 1, "kind": "face",
               "descriptor": { /* see §10 descriptor fields */ } },
  "anchor":  { "worldPoint": [12.0, 3.5, 0.0],
               "surfaceUv":  [0.25, 0.75],
               "localFrame": { "origin": [12.0,3.5,0.0], "x": [1,0,0], "y": [0,1,0], "z": [0,0,1] },
               "adjacencyHint": "d41d8cd98f00b204" }
}
```

- `primary.kind` ∈ `body` | `face` | `edge` | `vertex`.
- `intent.descriptor` is the frozen descriptor captured when the ref was authored;
  it is **evidence, never identity** (Invariant 2). The worker MUST NOT overwrite
  the stored anchor with an op's own output (Invariant 3).

**Sketch** (`op.sketch`) — materializes a sketch feature; sketch geometry is
authored/solved in the [solver lane](#74-sketch-solver-lane) but a plan carries
the full authoritative sketch so replay is deterministic.

```json
// params
{
  "sketchId": "sk_1",
  "plane": {
    "kind": "XY",
    "origin": [0,0,0], "xAxis": [0,1,0], "yAxis": [-1,0,0], "normal": [0,0,1]
  },
  "hostFace": { "primary": { "bodyId": "body_1", "elementId": "el_…4a1", "kind": "face" },
                "intent": { /* … */ }, "anchor": { "worldPoint": [12.0, 3.5, 40.0] } },
  "frameTransportVersion": 1,
  "entities": [
    { "id": "e1", "type": "Line",   "p0": [0,0], "p1": [40,0] },
    { "id": "e2", "type": "Line",   "p0": [40,0], "p1": [40,20] },
    { "id": "e3", "type": "Arc",    "center": [0,20], "radius": 40, "start": [40,20], "end": [0,60] },
    { "id": "e4", "type": "Circle", "center": [10,10], "radius": 3 },
    { "id": "e5", "type": "Ellipse", "center": [20,10], "majorR": 6, "minorR": 3, "rotation": 0.25 }
  ],
  "constraints": [
    { "id": "c1", "type": "Horizontal", "entities": ["e1"] },
    { "id": "c2", "type": "Coincident", "entities": ["e1", "e2"], "positions": ["End","Start"] },
    { "id": "c3", "type": "Distance",   "entities": ["e1"], "value": 40.0 }
  ]
}
```

- `plane.kind` ∈ `XY` | `XZ` | `YZ` | `custom`. A `custom` plane carries an arbitrary
  `origin`/`xAxis`/`yAxis`/`normal` and is what a sketch attached to a DATUM or a
  model FACE sends. It is the **AUTHORED** frame, frozen when the sketch was
  created and never rewritten by a regen; `hostFace` below is what lets the worker
  re-seat it. (A DATUM attachment is still core-owned and does not cross the wire
  — see the 2026-07-26 changelog entry, narrowed by the 2026-09-15 one.)
  **Hard invariant — non-standard
  XY basis** (ported verbatim from OneCAD-CPP `Sketch.h` `SketchPlane::XY()`):
  `xAxis = (0,1,0)`, `yAxis = (−1,0,0)`, `normal = (0,0,1)` (User X → World Y+,
  User Y → World X−). `XZ` = `{x:(0,1,0), y:(0,0,1), n:(1,0,0)}`; `YZ` =
  `{x:(−1,0,0), y:(0,0,1), n:(0,1,0)}`. Producers MUST send these exact bases for
  the named planes; readers MUST lock-test them.
- `entities[].type` ∈ `Point` | `Line` | `Arc` | `Circle` | `Ellipse` | `Spline`.
  - **Solver-lane entity support (§7.4).** The sketch solver lane materializes
    `Point` | `Line` | `Arc` | `Circle` | `Ellipse`. `Spline` is **UNSUPPORTED**
    on the solver lane: a `SketchUpsert`/gesture carrying one fails wire
    translation (recoverable `OP_FAILED`, "unsupported entity type"). It remains
    valid in the frozen Sketch op geometry for future solver support.
  - An **`Ellipse`** carries its center INLINE exactly like `Circle`, plus the
    three shape scalars:

    ```json
    { "id": "e5", "type": "Ellipse", "center": [0,0], "centerRef": "<uuid>",
      "majorR": 6.0, "minorR": 3.0, "rotation": 0.25, "construction": false }
    ```

    `majorR`/`minorR` are the semi-axes in mm; `rotation` is the major axis's
    angle from the sketch +X axis in **radians** (optional, default `0`), the
    same wire-domain rule the `Angle` constraint follows. The reader mints the
    center `Point` itself and registers the `<id>.center` handle (the `Circle`
    contract), so the center is addressable as a `SolveDrag` `pointId`.
    **Parameter normalization**: a reader MAY enforce `majorR >= minorR` by
    swapping the radii and adding π/2 to `rotation` (the reference implementation
    does — `Sketch::addEllipse`). A reader that normalizes MUST echo the
    normalized `majorR`/`minorR`/`rotation` on its return wire, so a producer
    never re-sends parameters the reader does not hold.
  - An **`Arc`**'s START and END points are addressable. The reader mints a
    `Point` for each at its derived coordinate (center + radius + angle) and
    registers the handles `<id>.start` and `<id>.end`, exactly as it mints and
    registers `<id>.center` for a `Circle`/`Arc`/`Ellipse`. The three are kept
    consistent by an **internal, DOF-neutral arc-rules constraint** (the
    reference implementation uses PlaneGCS `addConstraintArcRules` under the
    reserved tag `0`): it adds four parameters and four independent equations, so
    the diagnosed `dof` is unchanged, and — being internal — it MUST NOT appear
    in `conflicting[]` or be reported as a redundant constraint. Consequences,
    both normative: **any** point-taking constraint slot MAY name an arc with
    `positions` `Start`/`End` (see **PointRef** below), and a `SolveDrag` MAY
    address `<id>.start` as its `pointId` (§7.4). A reader that does not mint
    them MUST fail such a constraint loudly rather than silently binding the
    arc's center.
    The arc's stored parameterization is unchanged — it is still
    center + radius + `startAngle`/`endAngle`, and a reader echoing solved
    geometry back MUST echo whichever endpoint form the request carried
    (`start`/`end` coordinates, or `startAngle`/`endAngle`).

  - **`PointRef` — how a constraint slot names a point (normative).** A slot that
    takes a POINT is either:
      1. a **point-entity id** — the entity referenced IS the point; or
      2. an **owner id + a role**, where the role names one of the owner's
         registered point handles: `<id>.start`, `<id>.end`, `<id>.center`,
         `<id>.p0`, `<id>.p1`.
    The role travels in the constraint's `positions` array, positionally aligned
    with `entities`. **An ABSENT `positions` array and an EMPTY-STRING slot are
    equivalent and both mean form (1)** — this convention was implemented on both
    sides long before it was written down, and is now normative.
    Every point-taking slot of every kind accepts both forms:
    `Coincident` (point1, point2) · `Fixed` (point) · `Midpoint` (point) ·
    `OnCurve` (point) · `HorizontalDistance` (point1, point2) ·
    `VerticalDistance` (point1, point2) · `Symmetric` (point1, point2) ·
    `Distance` (entity1/entity2, when that slot is a point).
    A role naming a handle the reader has not registered MUST fail loudly
    (`OP_FAILED`) — never silently bind the owner entity instead.
  - **`OnCurve` carries TWO different positions and they must not be conflated.**
    `positions[0]` is the POINT's own role (a `PointRef` role, per above);
    `positions[1]` is the `CurvePosition` saying where ON THE CURVE the point is
    pinned. A producer that writes the curve position into slot 0 has authored a
    different constraint than it intended.
  - A `Circle`/`Arc`/`Ellipse` returned by the solver lane
    (`enter_sketch`/`get_sketch` return wire) carries an **optional `centerRef`**
    — the backend point-entity uuid of its center — alongside the inlined
    `center` coordinate. Producers of the return wire SHOULD emit it so re-entry
    hydration can re-own the center point (avoiding orphaned child Points);
    readers MUST treat it as optional. On inbound solver-sync wire, a present
    `centerRef` MUST be a nonempty string referencing a `Point` entity in the
    same sketch. It binds the curve to that Point, whose coordinates and primary
    handle remain authoritative. Malformed, unresolved, or non-Point references
    MUST fail translation; they MUST NOT fall back to inline coordinates.
    Producers retain the finite inline `center` for legacy compatibility. When
    `centerRef` is absent, the worker synthesizes the inline center as before.
- `entities[].construction` (bool, **optional**, default `false`) — reference-only
  geometry (construction/centerline). Readers MUST default an absent field to
  `false`; producers SHOULD emit it explicitly. Construction entities are
  **EXCLUDED from loop/region detection** — both `SketchRegions` (§7.4) and
  plan-time profile derivation — so flipping the flag changes the region set
  exactly as REMOVING the entity would, while the ids of the remaining regions
  are **unchanged** (a region signature derives only from its loop's edge ids,
  §7.4). Construction entities are nevertheless **still materialized in the
  solver**: they carry DOF and constraints referencing them participate in every
  solve, exactly like real geometry. A child point synthesized by a reader for an
  inline-coordinate parent (line endpoints, arc/circle centers) inherits that
  parent's flag.
- `entities[].referenceLocked` (bool, **optional**, default `false`) — geometry
  PROJECTED from the model face a sketch is attached to (`attachment.kind`
  `hostFace`). Readers MUST default an absent field to `false`; producers MUST
  emit it **only when `true`** (so a sketch with no locked geometry is
  byte-identical to one authored before the flag existed). A child point
  synthesized by a reader for an inline-coordinate parent inherits the parent's
  flag, exactly as `construction` does. A point referenced by id (`p0Ref`/
  `p1Ref`) carries its OWN flag and MUST NOT be relabelled by its parent.

  It is the deliberate OPPOSITE of `construction` on the axis that matters most:

  | flag              | bounds regions | editable | in the solver |
  |-------------------|----------------|----------|---------------|
  | `construction`    | **no**         | yes      | yes           |
  | `referenceLocked` | **yes**        | **no**   | pinned        |

  - **NOT excluded from loop/region detection.** A locked loop bounds a region
    like any other geometry — extruding a profile off the projected face boundary
    is the whole point of projecting it. Region ids are unaffected by the flag
    (a signature derives only from its loop's edge ids, §7.4), so setting or
    clearing it never remaps a region.
  - **Readers MUST refuse geometry-mutating edits** naming locked geometry:
    removal (including anything a removal would cascade onto), repositioning,
    splitting, dragging, a `construction` flip, and any partial translation of a
    set containing locked geometry (refuse the whole translation rather than
    shear the sketch). Refusal is loud and mutates nothing — a projected boundary
    that has silently drifted from its face is worse than a rejected edit.
  - **Constraints MAY reference locked geometry**, of any kind. That is how a
    profile snaps to the face boundary (`Coincident` onto a locked arc's
    `<id>.start`, a `Distance` from a free point, …). Immobility does not come
    from vetoing the constraint; it comes from the solver.
  - **Locked entities are fully pinned in the solver.** A reader MUST hold every
    parameter a locked entity owns at its current value, so a constraint spanning
    locked and free geometry can only ever move the FREE side. The pins are
    INTERNAL — same reserved tag `0` contract as the arc rules above: never
    surfaced in `conflicting[]`, never reported as redundant, and counted in the
    §7.4 naive-dof fallback (which must subtract one equation per pinned scalar,
    two per pinned point). The reference implementation pins the entity's own
    parameterization — a `Line`'s two endpoint points; a `Circle`'s center point
    and radius; an `Arc`'s center point, radius and start/end ANGLE (its
    `<id>.start`/`<id>.end` then follow from the arc rules; pinning those
    positions directly would add two redundant equations and become singular on a
    180° arc) — and skips any point an explicit `Fixed` constraint already holds.
    An `Ellipse` is not registered with PlaneGCS at all, so it carries no pins.
- `constraints[].type` ∈ the 21 kinds — the 18 ported verbatim from OneCAD-CPP
  `SketchTypes.h ConstraintType` (`Coincident`, `Horizontal`, `Vertical`,
  `Fixed`, `Midpoint`, `OnCurve`, `Parallel`, `Perpendicular`, `Tangent`,
  `Concentric`, `Equal`, `Distance`, `HorizontalDistance`, `VerticalDistance`,
  `Angle`, `Radius`, `Diameter`, `Symmetric`) plus the two POINT-PAIR axis
  alignments added by the snap-engine hardening program: `HorizontalPoints`,
  `VerticalPoints`, plus explicit endpoint `TangentAtPoint`.
  - **`TangentAtPoint`.** Two owning curves and two REQUIRED endpoint roles:

    ```json
    {"id":"tangentA","type":"TangentAtPoint","entities":["lineA","arcB"],
     "positions":["End","Start"]}
    ```

    Each owner MUST be a Line or Arc; Line–Line, Line–Arc and Arc–Arc are
    supported. Both positions MUST be `Start` or `End`. Circle, partial/missing
    positions, center/arbitrary roles and unresolved owners refuse loudly.
    The endpoints MUST be structurally welded: a direct `Coincident` between
    their resolved references, or the same authored Point for line endpoints.
    Line endpoint references canonicalize to their actual Point identity;
    Arc endpoints retain owner plus role. Weld order in the constraint array
    does not matter. Coordinate proximity and transitive coincidence do not
    establish this explicit relationship. The separate weld contributes two
    equations; `TangentAtPoint` contributes **one** authored angular equation.

    Lowering uses one fixed `AngleViaPoint` row. The target is selected once
    from the actual curve normals at the welded point: aligned ⇒ 0, opposed ⇒ π.
    The fixed target remains outside solver unknowns. Arcs supply complete
    center/radius/angles/start/end geometry. Zero directions, invalid radii or
    arc extents, unresolved endpoints, missing welds, ambiguous seeds and
    post-solve angular/weld failures refuse before accepted store mutation,
    including during drag. Named reasons are `TANGENT_ENDPOINT_UNRESOLVED`,
    `TANGENT_ENDPOINT_NOT_WELDED`, `TANGENT_DEGENERATE_OPERAND`,
    `TANGENT_BRANCH_AMBIGUOUS`, and `TANGENT_RESIDUAL_EXCEEDED`.

    Residuals use **radians**, with inclusive local budget `0.0001 / L`:
    `L=max(line lengths, arc radii)` over the two operands. The weld retains
    its own 0.0001 mm budget. Internal ArcRules retain tag 0; this angular row
    uses the authored constraint ID/tag for diagnostics and rank reporting.

    **Compatibility.** The distinct kind prevents old readers from silently
    interpreting endpoint tangency as entity-level `Tangent`. Workers advertise
    `constraint.tangentAtPoint` in Hello capabilities; Rust requires it before
    endpoint-bearing SketchUpsert or ExecutePlan dispatch, including captured
    gesture worker clients. Unknown kinds MUST fail closed. Existing 20 kinds,
    generic `Tangent` and its serialized bytes stay unchanged by this constraint.
    Persistence stores both roles without defaults and preserves exact IDs.
    Replay fixture: `fixtures/sketch_tangent_endpoint.ndjson`.

  - **`HorizontalPoints` / `VerticalPoints`.** Two `entities`, both POINT slots
    (so both accept the owner+role `positions` form an arc endpoint needs), no
    `value`. `HorizontalPoints` asserts the two points share a **y**;
    `VerticalPoints` asserts they share an **x**. Each removes **1** DOF.

    These are deliberately NOT expressible with the existing kinds:
    `Horizontal`/`Vertical` are **line-form only** (one `entities` slot, and the
    C++ class stores a single `m_lineId`), so they cannot state an alignment
    between two points that no single line joins; and a zero-valued
    `HorizontalDistance`/`VerticalDistance` is a **driving dimension** — it
    renders, edits and deletes as a dimension, which is not what an inferred
    alignment is. A reader MUST NOT reinterpret one as the other.

    ```json
    {"id": "…", "type": "VerticalPoints", "entities": ["e1", "e2"]}
    // an ARC endpoint on either side rides the same `positions` form Coincident uses:
    {"id": "…", "type": "HorizontalPoints", "entities": ["a1", "e2"],
     "positions": ["start", ""]}
    ```

    **Compatibility.** Purely additive: no existing constraint's bytes change,
    and a document that never authors one is byte-identical to before. A reader
    older than this entry does not know the kinds and MUST refuse them by name
    rather than silently dropping them (§13). Minimum compatible worker: any
    build carrying `HorizontalPointsConstraint` / `VerticalPointsConstraint`.
  - **Units.** The `Angle` constraint's `value` is in **radians** on the wire
    (parity with OneCAD-CPP `AngleConstraint`/PlaneGCS and Rust
    `Constraint::Angle`), distinct from op-param angles (`angleDeg`,
    `draftAngleDeg`) which are degrees. UI layers author/display degrees and
    MUST convert at the wire boundary. When `value` is present it is radians,
    unconditionally (the worker previously treated it as degrees). The legacy
    aliases `angleDeg` and `angle`, read only when `value` is absent, stay
    **degrees**; they are never reinterpreted as radians.
- **`hostFace` (OPTIONAL, UX-2026-09-14 WP-1, 2026-09-15)** — the model FACE this
  sketch is glued to, as the SAME typed semantic reference shape Extrude's
  `targetFace` uses (identity + evidence + anchor, see **Semantic reference**
  above). Present only for a `hostFace`-attached sketch whose record carries the
  dependency; absent for world- and datum-hosted sketches and for every record
  authored before this entry, which therefore stay byte-identical on the wire.

  **NOT an `inputs[]` entry.** Like `PlaceComponent`'s `mate.target`, `hostFace`
  rides `params` and is resolved by the `Sketch` step itself, never by the generic
  input pre-flight. Two reasons, both normative: an unresolvable host must halt
  THIS step rather than zero the plan's bodies, and the pre-flight's own repair
  path skips the op entirely, which would leave the sketch unmaterialized for every
  downstream profile. The §9 items the step emits still address it as
  `"<opId>.input0"` — the slot the Rust side's `element_refs_mut` returns it at.

  **What the worker does with it.** It resolves the face against the body AT THIS
  STEP — tracked binding first, then the §10 descriptor stage — under a gate
  STRICTER than the ladder's own: an `AutoBind` is accepted only at `score ≥ 0.85`
  AND `margin ≥ 0.10`, so the anchor-decided binds §10 admits below margin are
  refused here as `ambiguous`. It then RE-SEATS the authored frame onto the
  resolved plane (**plane re-seating**, not rigid following):

  ```text
  d  = (p₁ − o₀)·n₁        o₁ = o₀ + d·n₁                  (project the origin)
  q  = x₀ − (x₀·n₁)·n₁     h  = ‖q‖    x₁ = q/h        (Gram-Schmidt the X axis)
  y₁ = n₁ × x₁
  ```

  with `n₁` the resolved face's ORIENTATION-CORRECTED normal (reversed for a
  `REVERSED` face). Every stored `(u,v)` is carried verbatim, so local distances,
  angles and region ids are untouched. Normative consequences:
  - **`h ≤ τGS = sqrt(DBL_EPSILON)`** (the frozen X axis lies along `n₁`) is
    `sketchFrameIllConditioned`. The Gram-Schmidt-against-Y fallback is computed as
    repair evidence and MUST NOT be published: it is discontinuous at the
    singularity, so publishing it would silently spin the sketch.
  - **Planarity is a surface-TYPE predicate** with no distance epsilon. A resolved
    host whose surface is not a plane is `sketchHostNonPlanar`; an approximately
    planar cylinder or spline is never fitted.
  - **A reversed normal is FOLLOWED**, never re-signed toward the frozen one, and
    reported as the `SKETCH_HOST_NORMAL_REVERSED` info diagnostic.
  - **Spin about the normal is undetectable.** An unchanged face and the same face
    rotated about its own normal supply identical plane inputs, so `F₁ = F₀` there
    by definition. Rigid following would need transform evidence the sketch does
    not carry.
  - **The seat witness is the transported ANCHOR, not the origin.** An unchanged
    annular face legitimately places its plane origin inside its own central hole,
    so the origin classifying `OUT` is advisory only. The frozen `anchor.worldPoint`
    is expressed in the authored frame's `(u,v)`, re-planted in the candidate frame
    and classified against the resolved face at the face's OWN `BRep_Tool::Tolerance`:
    `IN`/`ON` seats, `OUT` is `sketchSeatOffFace`, `UNKNOWN` is
    `sketchSeatUnmeasurable`. The witness is classified even when the plane did not
    move: a face that shrank under an unchanged plane still loses its sketch.
    **There is no exemption.** The anchor a producer freezes is a point the kernel
    classified IN/ON the face — [§7.6](#projectfaceboundary) `exact.anchor` exists to
    supply one — so `OUT` means the sketch genuinely left its host, even when the
    anchor coincides with the plane origin. A LEGACY record whose anchor is the
    face's plane LOCATION and lies outside it therefore reports `sketchSeatOffFace`,
    which is the honest verdict for a seat nobody can vouch for; re-picking the face
    freezes an on-face anchor and clears it. An ABSENT anchor is
    `sketchSeatUnmeasurable` — no witness is never "seated".
  - **The transport is recomputed from the AUTHORED frame on every regen**, never
    from the previously published one, and is a fixed point when nothing moved.
  - **Every unresolvable host halts.** A host whose BODY is absent from the plan, or
    whose reference names no body at all, reports the ladder token `no-candidates`;
    a host the resolver LOOKED for and could not confidently pick out reports the
    ladder's own token (`ambiguous` / `low-confidence`) together with its RANKED
    CANDIDATES; and an `AutoBind` that clears the ladder but not the stricter host
    gate reports `ambiguous`. In every case the step carries the §9 item, becomes
    `needsRepair` and stops the plan at `m−1` (§8).

    This is only honest because the frozen `anchor.worldPoint` is a point the kernel
    classified ON the face ([§7.6](#projectfaceboundary) `exact.anchor`). While it
    was the face's `gp_Pln` LOCATION — which on an imported body routinely lies
    nowhere near the face it came from — the anchor feature contributed nothing to
    the score, a correct and unambiguous host bound at 0.75, and RE-PICKING the face
    re-froze the same location, so no halt could ever be cleared. Measured
    2026-09-15 on `src-tauri/tests/step_import_gate.rs` PHASE 4: the correct face at
    margin 0.20 scored **0.75** with the plane-location anchor (0,0,10) against a
    face centred at (−5,215,10), and **1.00** with the on-face anchor.
  - Each of the five POST-resolution refusals — non-planar, ill-conditioned, invalid
    frame, seat off-face, seat unmeasurable — leaves the AUTHORED frame standing and
    DOES halt: there the host was found and genuinely cannot seat the sketch, and
    re-picking is a real fix. The sketch is Rust-owned document state and is NOT
    dropped in any case; what halts is every downstream feature that would otherwise
    have cut against a guessed plane.
- **`frameTransportVersion` (OPTIONAL, integer, UX-2026-09-14 WP-1)** — the
  transport policy the producer authored against; `1` is the rule above. Absent
  means `1`. A reader that does not implement the value MUST refuse the step as
  [§8](#8-error-taxonomy) `UNSUPPORTED` rather than silently re-seating under a
  different rule (§13). It is deliberately NOT a §9 repair: nothing is wrong with
  the binding, the reader is simply older than the policy.

**Extrude** (`op.extrude`) — end conditions `Blind` / `ThroughAll` / `Symmetric`
/ `ToNext` / `ToFace`, optional two directions. Field names ported from
OneCAD-CPP `ExtrudeParams`.

```json
// inputs: [] — the profile does NOT ride in inputs[]; see "Profile binding" below
// params
{
  "sketchId": "sk_1",             // profile sketch (see "Profile binding")
  "regionId": "r_ac127d8846949…",
  "regionIdentityVersion": 3,    // new authoring; persisted V1/V2 remain frozen
  "regionAnchor": [12.0, 8.0],   // optional (WP-B): a point strictly INSIDE the picked cell, sketch UV
  "distance": 25.0,
  "draftAngleDeg": 0.0,
  "extrudeMode": "Blind",         // Blind | ThroughAll | Symmetric | ToNext | ToFace
  "booleanMode": "NewBody",       // NewBody | Add | Cut | Intersect
  "targetBodyId": "",             // for Add/Cut/Intersect
  "twoDirections": false,
  "extrudeMode2": "Blind",        // direction-2 end condition (when twoDirections)
  "distance2": 0.0
  // For ToFace, add "targetFace" (direction 1) and/or "targetFace2"
  // (direction 2) — a **semantic reference** object (same {primary, intent,
  // anchor} shape as the "Semantic reference" above and the fillet edge refs):
  // "targetFace": {
  //   "primary": { "bodyId": "body_1", "elementId": "el_…", "kind": "face" },
  //   "intent":  { "version": 1, "kind": "face", "descriptor": { /* §10 */ } },
  //   "anchor":  { "worldPoint": [12.0,3.5,0.0], "surfaceUv": [0.25,0.75] }
  // }
}
```

- `targetFace`/`targetFace2` are **typed semantic refs**, not bare ids
  (amended 2026-07-16 — see [Changelog](#14-changelog)). A bare `targetFaceId`
  string could carry no anchor/intent, so a ToFace target would be
  **un-repairable** across parametric edits, violating Invariants 2/3; the typed
  ref lets the resolution ladder rebind it. Absent for non-`ToFace` extrudes.
- **Generator slots (2026-11-04).** An Extrude whose profile carries
  `regionIdentityVersion` 2 or 3 records, in the worker's topology-owner ledger
  (§7.3 Hole "Per-hole identity"), a Generator-scoped Known claim
  `{producer: opId, slot}` per element its profile generated: faces
  `side:<entityId>` (the wall of that profile edge) and `cap:0` / `cap:+` /
  `cap:-` (start, end, symmetric-side cap; a face is a cap when
  |n·dir| ≥ 0.5, so caps need not be planar); edges `edge:<a>|<b>` over their
  two faces' slots, sorted. Vertices carry no slot. Legacy profiles (no
  `regionIdentityVersion`) carry no slots on any path.
  - Slots are unique per tool AND kept unique per body: a shape with no unique
    slot gets no claim, and after every history application a `(producer, slot)`
    held by more than one shape of the body is cleared on all of them (a split
    clears it; the claims stay Known for the producer). Cleared slots never come
    back through inheritance.
  - Add/Cut inheritance: a tool shape's slot carries onto a result shape only
    when exactly one same-kind Modified/IsSame image of that tool shape exists,
    the result shape is the image of no other tool shape, and no Generated
    image reaches the result shape. A root with two or more images passes its
    slot to none of them; a result shape imaged from two or more roots gets no
    slot.
  - Pristine: a Generator claim is pristine when the element was born at the
    Extrude or is carried only by IsSame survivors (an IsSame tool image in an
    Add/Cut keeps the claim pristine). A Modified (trimmed or split-continued)
    image still inherits the slot but is NOT pristine, and so does a Modified
    successor in a later history; merging claims ANDs the flag. `AcquireElementIds`
    stamps the slot whether or not the holder is pristine.
  - The Generator scope never compares equal to Hole's point scope, so a Hole
    `originSlot` filter cannot admit a Generator claim and vice versa.
  - FeaturePattern: a ref's `descriptor.generatorSlot` whose `recordId` is a
    selected source is rewritten to the instance's virtual opId; unlike
    `originSlot`, one whose producer is NOT selected (or is malformed) is
    ERASED, because an instance edge was not generated by the source's record.
    A ref on a shared host face is left unchanged (neither rewritten nor
    erased), exactly like `originSlot`: it names the same host shape.
- `ToFace` means the SELECTED BOUNDED FACE, not merely its underlying support
  surface. The target MUST be PLANAR; a curved one is refused by name. Two
  construction lanes, split by the angle between the extrude direction `d` and
  the target normal `n`:
  - **Perpendicular** (angle ≤ `1e-7 rad`) — the constant-distance lane. A
    single signed distance terminates the whole profile, and the translated
    profile must be fully covered by the selected trimmed face.
  - **Tilted** (angle > `1e-7 rad`) — the EXACT variable-height lane
    (amended 2026-08-20 — see [Changelog](#14-changelog); previously refused
    outright). The terminating height `h(p) = ((T0 − p)·n)/(d·n)` is AFFINE over
    the profile, so the prism is built past that height's furthest reach and
    trimmed by the target plane's HALF-SPACE on the profile's side. The cap is
    then the target plane's own surface rather than a fitted one, and the height
    varies linearly across the profile. A constant-distance flat cap is never
    substituted, in either lane.

  Whichever lane runs, the result is PROVEN before publication:
  - the whole profile must terminate on ONE side of the plane. A plane the
    profile straddles, sits on, or has already passed is degenerate — extruding
    part of the footprint backwards is an ambiguity, not a termination — and so
    is a plane that CONTAINS the extrude direction, which no distance reaches;
  - the terminating cap must lie ON the target plane within the SEMANTIC angular
    and length budgets, and must be the FULL oblique section of the profile:
    `capArea · |d·n| == profileArea` exactly, since a planar section of a prism
    projects onto the profile with factor `|d·n|`. That identity is also what
    makes the trim solid's own sizing provable rather than merely generous;
  - the cap must be CONTAINED by the bounded target face. A laterally disjoint,
    smaller, holed, or partially overlapping target is refused in BOTH lanes.

  The §8 top-level code stays `OP_FAILED`; the following are
  `diagnostics[].code` values carrying evidence under `{toFace:{refId, …}}`,
  mirroring the draft family above:

  | code | stage | meaning | evidence beyond `refId` |
  |---|---|---|---|
  | `EXTRUDE_TO_FACE_TARGET_NOT_PLANAR` | `classify` | the selected target face is not planar (a cylinder, a spline surface) | `{targetPlanar: false}` |
  | `EXTRUDE_TO_FACE_DEGENERATE` | `classify` | the target plane CONTAINS the extrude direction, so no distance reaches it | `{directionDotNormal}` |
  | `EXTRUDE_TO_FACE_DEGENERATE` | `classify` | the profile straddles or sits on the target plane, so part of it would extrude backwards | `{minHeight, maxHeight, authoringResolution}` |
  | `EXTRUDE_TO_FACE_DEGENERATE` | `build` | the trim left no material at all | `{solids: 0}` |
  | `EXTRUDE_TO_FACE_NOT_COVERED` | `classify` (perpendicular) | the selected bounded face does not cover the translated profile | `{capArea, coveredArea, areaTolerance}` |
  | `EXTRUDE_TO_FACE_NOT_COVERED` | `build` (tilted) | the selected bounded face does not cover the whole terminating cap | `{capArea, coveredArea, areaTolerance, capFaces}` |

  Every other ToFace failure — a target coincident with the sketch plane, an
  unmeasurable profile, a cap the construction cannot prove complete, an OCCT
  build or boolean that did not complete — stays an untyped `OP_FAILED` message.
  The rule is that a code exists where it tells the author which selection to
  change; an error that names no author-fixable selection does not get one, and
  MUST NOT be routed on by text. An unresolvable `targetFace` ref remains
  NeedsRepair STATE, never an error (Invariants 2/3).
- `ToNext` intersects the target body with the entire forward profile sweep and
  terminates at the EXACT directional minimum of that bounded intersection —
  extrema in EDGE and FACE interiors included, not only its topological vertices.
  Finite rays from vertices/centroid are not sufficient evidence: a tiny interior
  ledge must terminate the feature even when every such sample misses it, and a
  curved first contact (a cylinder's bottom generatrix, a tilted rim's low point)
  carries no vertex to sample at all. An extremum that cannot be established is
  UNKNOWN and refuses the operation by name — never downgraded to the weaker
  vertex answer.
- **"Next" is not simply "nearest".** Each solid of the intersection is one
  contiguous material run. A run that begins AT the sketch plane is the profile's
  own SEAT — the sketch was drawn on (or inside) the target body, which is how a
  through-pocket is normally authored — and the next face is then where the sweep
  LEAVES that material: the run's maximum, not its minimum. A void inside the
  body splits the intersection, so a seated run ends at the void's near wall,
  which is the correct termination there too. With no seated run the profile
  starts in free space and termination is the minimum of the intersection.

- **`Symmetric` and two-direction extrudes are ONE prism** (kernel-hardening WP-D,
  2026-09-02). `Symmetric` builds a single prism of length `|distance|` centred on
  the sketch plane (`distance` is the TOTAL, half on each side — the corpus
  semantics); a two-direction extrude whose legs are both plain distances (Blind /
  ThroughAll / ToNext / parallel ToFace) builds a single prism from the profile
  shifted back by `distance2` sweeping `distance + distance2`. Only a TILTED
  `ToFace` leg keeps the two-prism fuse, and that path merges the coplanar wall
  halves (`ShapeUpgrade_UnifySameDomain`). A rectangle therefore always yields the
  6-face / 12-edge / 8-vertex box; a mid-plane seam is a defect.
- **Two-direction legs are non-negative lengths along their own side.** With
  `twoDirections:true`, a negative `distance` or `distance2` is refused by name
  (`EXTRUDE_TWO_DIRECTION_NEGATIVE_LEG`, `stage:"classify"`, evidence
  `{extrude:{distance,distance2}}`); a negative leg used to build both prisms on one
  side with the shorter one silently absorbed. The same contract applies to each
  RESOLVED leg (kernel audit 2026-11-11): a `ToFace` leg (parallel or tilted)
  whose target lies on the OTHER side of the sketch plane resolves to a negative
  extent and is refused `EXTRUDE_TWO_DIRECTION_LEG_WRONG_SIDE` (`stage:"classify"`,
  evidence `{extrude:{leg,endCondition,resolvedDistance}}`) — it used to grow along
  the first leg and publish a valid but wrong solid. A single-direction `ToFace`
  whose target is behind the profile stays a legal backward extrude.
- **`ThroughAll` is a tool extent, never published material.** With `NewBody` there
  is no reference body to reach through, so the combination is refused by name
  (`EXTRUDE_THROUGH_ALL_NO_TARGET`, `stage:"classify"`); it used to publish a 10⁵ mm
  prism. With `Add` the tool ends EXACTLY at the target's far extent along the
  extrude direction (the exact directional maximum over the target body, edge and
  face interiors included), so the joined material never overshoots the far face;
  `Cut`/`Intersect` keep the deliberate overshoot past the far face.
- **Boolean result policy** (shared with Boolean and Revolve, WP-C): a boolean-mode
  `Add` whose result holds MORE solids than the target did — the tool never touched
  the target, OCCT's fuse "succeeded" as a compound of both — is a recoverable
  `OP_FAILED` carrying diagnostic `EXTRUDE_ADD_DISJOINT` (`stage:"publish"`,
  evidence `{boolean:{operation,targetBodyId,targetSolids,solidCount}}`); the
  target keeps its id, geometry and every tracked element. It is NEVER published
  as a split (which retired the target id and dropped its partition). A `Cut` /
  `Intersect` that leaves no material is likewise a recoverable `OP_FAILED` with
  diagnostic `EXTRUDE_EMPTY_RESULT` and the target untouched — never a silent
  `deleted` lifecycle event. Revolve carries the same two codes as
  `REVOLVE_ADD_DISJOINT` / `REVOLVE_EMPTY_RESULT`. Cross-track fixture:
  `protocol/fixtures/extrude_add_disjoint_refusal.ndjson`.
- **Cut effect policy** (shared by EVERY subtracting tail — Extrude `Cut`, Revolve
  `Cut`, Boolean `Cut`; UX-2026-09-14 WP-1, 2026-09-15). A `Cut` that removes no
  DEMONSTRABLE material is a recoverable `OP_FAILED`, symmetric with the
  Add-disjoint refusal above: a feature that changes nothing must not report
  success. The predicate is measured, not assumed —
  `BRepGProp::VolumeProperties(shape, props, Eps)` returns the relative error the
  integration ACHIEVED, so the measurement bound is per-call:

  ```text
  a  = authoring resolution (1e−3 mm)          ΔV = V_before − V_after
  U  = errBefore·V_before + errAfter·V_after     εV = a³ + U
  |ΔV| ≤ εV   ⇒ CUT_NO_EFFECT
  ΔV  < −εV   ⇒ CUT_VOLUME_INCREASED
  either volume non-finite or unmeasurable ⇒ CUT_VOLUME_UNMEASURABLE
  ```

  The SEMANTIC floor `a³` and the MEASUREMENT bound `U` are deliberately separate:
  `a³` alone would let a large body's integration noise pass as a real removal,
  and any size-scaled epsilon (`a·L²` gives `1000 mm³` at `L = 1000 mm`) would
  refuse a genuine `5 mm³` pocket. All three codes carry `stage: "publish"` and
  evidence `{boolean:{operation, targetBodyId, volumeBefore, volumeAfter,
  toleranceMm3, relErrBefore, relErrAfter}}` — the same evidence envelope the
  policy above uses, plus `toolBodyId` on a standalone Boolean. A refused step
  emits NO `planStep`, so the diagnostic rides `PlanPrepared.perStepResults[].diagnostics`
  and `error.detail.diagnostics` (§3.2); the target keeps its id, geometry and every
  tracked element. Cross-track fixture:
  `protocol/fixtures/sketch_host_face_reseat.ndjson`.
- **Draft is applied completely and measured, or refused — never silently
  degraded.** V1 proves draft semantics only for a single-direction `Blind`
  extrusion; any other end condition or `twoDirections:true` is refused until its
  direction/neutral-plane contract is implemented. A non-zero `draftAngleDeg`
  must be accepted on every eligible planar side face, every wall must have a
  measurable result successor at the requested angle, the builder must complete,
  and the result must differ from the undrafted prism. Otherwise the step is a
  recoverable `OP_FAILED` carrying one of the draft diagnostic codes
  (`stage:"build"`, evidence `{draft:{angleDeg,eligibleFaces,addedFaces}}`):

  | code | meaning |
  |---|---|
  | `EXTRUDE_DRAFT_NO_PLANAR_FACE` | the profile has no planar side face to draft (e.g. a circular profile) |
  | `EXTRUDE_DRAFT_NO_FACE_ACCEPTED` | eligible walls existed; the kernel rejected every one |
  | `EXTRUDE_DRAFT_PARTIAL_ACCEPTANCE` | the kernel accepted only part of the eligible wall set; partial fulfillment is forbidden |
  | `EXTRUDE_DRAFT_END_CONDITION_UNSUPPORTED` | a non-Blind or two-direction request has no proven draft direction contract |
  | `EXTRUDE_DRAFT_SEMANTIC_MISMATCH` | a wall successor is missing/unmeasurable or its measured angle differs from the request |
  | `EXTRUDE_DRAFT_NO_CHANGE` | the builder completed and changed nothing (adds `volumeBefore`/`volumeAfter`) |
  | `EXTRUDE_DRAFT_BUILD_FAILED` | the draft build itself failed or threw |

  These are diagnostic codes only; the §8 top-level code stays `OP_FAILED`. The
  preview lane reports the same code as the commit for the same candidate.

**Profile binding (NORMATIVE, Extrude / Revolve / Sweep).** The sketch profile is
carried as **flat `params.sketchId` + `params.regionId`**, NOT as a semantic ref
in `inputs[]`. A region is identified by the derived `regionId` (§7.4), which is
a stable, content-addressed identity and is matched EXACTLY. It carries no
`intent` subtree and does not enter the §10 resolution ladder — the semantic-ref
machinery does not apply to it. The optional `regionAnchor` below is a second,
independent evidence channel consulted only after an exact-id miss; it is not a
ladder, produces no score, and never overrides a matching id. Rust's core
`ExtrudeParams`/`RevolveParams` hold a typed `profile { sketchId, regionId,
regionIdentityVersion?, regionAnchor? }` object (`SketchRegionRef`); the wire
layer FLATTENS it (`crates/onecad-app/src/worker/wire.rs` `lift_profile_to_params` lifts
all four keys) and the worker reads the flat keys
(`worker/src/ops/OpCommon.cpp` `build_profile_face`). Producers MUST send the
flat form; a nested `params.profile` is not consumed by the worker.

**Region anchor (kernel-hardening WP-B, 2026-09-03; Extrude / Revolve).** A V3
`regionId` hashes the cell's bounding fragments INCLUDING their intersection
parameters, so any dimensional edit that moves a crossing re-mints every cell id
in the sketch and a dependent op used to fail `regionId … matched no selectable
region` on every such edit (measured: a 40×20 rectangle with a circle across one
edge; changing the circle's radius orphaned the extrude). The optional
`regionAnchor: [u, v]` (two finite numbers in sketch-plane coordinates — the
same 2D frame `entities[].at` / `p0` use and the XY of the §7.4 fill) names a
point inside the cell the user picked. Producers set it ONCE, at pick time, as
the centroid of the LARGEST-area triangle of the picked region's
`previewTriangles` fill — the triangle furthest from the boundary approximation,
which makes the choice deterministic and robust to the fill's chord error (a
near-boundary anchor classifies `ON` or `OUT` and refuses rather than
mis-binding) — and persist it verbatim; it is NEVER re-derived at regen (the fill
sampling may change between versions; a re-derived anchor would move the planner
hash of existing documents). A producer without the fill omits the field.
Absent ⇒ hash-neutral (the frozen serde form `#[serde(default,
skip_serializing_if = "Option::is_none")]` — `ChamferParams.distance2` /
`angleDeg` are the precedent — so existing documents replay byte-identically);
present ⇒ it IS a regen input and enters the planner hash, because it changes
what the op may bind to. A present `regionAnchor` that is not a two-element
array of finite numbers is a recoverable `OP_FAILED`, NOT a silently-dropped
optional field (the deliberate exception to §4's ignore-malformed-optional rule):
the anchor decides what the op may bind to, so a malformed one refuses by name
rather than falling through to the stale-id refusal and reading as a different
defect (`NaN`/`Infinity` are already `PROTOCOL_ERROR` per §4).

Resolution order in `build_profile_face` at every regen: (1) the exact
`regionId` — V3 `cell-v3` / V2 frozen / V1 legacy, unchanged; an EMPTY
`regionId` under `regionIdentityVersion` 2/3 is the existing hard error
("requires regionId"), and under V1 keeps the frozen first-region fallback — in
both cases the anchor is ignored;
an AMBIGUOUS id (two or more matches, including the V1 legacy-alias ambiguity) is
refused as today and never reaches the anchor. (2) Only when (1) matches NO cell
and `regionAnchor` is present: every cell's face is built with the same builder
the selected cell uses (a cell whose face fails to build is skipped), the anchor
is lifted into 3D through the sketch plane and classified with
`BRepClass_FaceClassifier` at the authoring resolution
(`kAuthoringResolutionMm`, 1e-3 mm — this tolerance decides `IN` versus `ON`);
exactly one `IN` cell binds; `ON` does not count; two or more `IN` hits are a
refusal, never a pick — a guess there would be the silent mis-bind this project
exists to prevent. (3) Otherwise the existing refusal that names the available
ids. A bind through (2) publishes a `warning` diagnostic
`REGION_REBOUND_BY_ANCHOR` (evidence `{ region: { from, to, anchor } }`) on that
step; the params are NEVER rewritten — the resolution repeats deterministically
on every regen, and only a user re-pick (or a future explicit migration) moves
the stored id. `PreviewOp` shares `build_profile_face`, so preview and commit
resolve identically. `PlaceComponent` `source.kind = "profile"` binds a package
face, not a sketch cell, and carries no anchor.

`inputs[]` still carries genuine semantic refs for elements that DO need the
ladder — the Extrude `ToFace` target face, typed Revolve body-edge axis,
fillet/chamfer edges, and shell open faces. For a plain `Blind` extrude `inputs[]`
is empty. A legacy Revolve axis keeps `inputs: []`; a typed body-edge axis owns
exactly `inputs[0]`, which is the same `params.axis.edgeRef` evidence.

Corrected 2026-07-26 — see [Changelog](#14-changelog). The earlier prose here
described a `SketchRegion` semantic ref in `inputs[]` that no layer has ever
produced or consumed.

**Revolve** (`op.revolve`) — field names from OneCAD-CPP `RevolveParams`.

```json
// inputs: [] for sketch-line/legacy-edge axes; typed body-edge axis echoes edgeRef at inputs[0]
// params
{
  "sketchId": "sk_1",
  "regionId": "r_ac127d8846949…",
  "regionIdentityVersion": 3,
  "regionAnchor": [12.0, 8.0],   // optional (WP-B), same rule as Extrude
  "angleDeg": 360.0,
  "axis": { "kind": "sketchLine", "sketchId": "sk_1", "lineId": "e1" },
              // axis.kind ∈ "sketchLine" {sketchId,lineId} | "edge" {bodyId,edgeId,edgeRef?} | "none"
  "booleanMode": "NewBody",       // NewBody | Add | Cut | Intersect
  "targetBodyId": ""
}
```

A legacy edge axis is exactly `{kind:"edge",bodyId,edgeId}` and remains
byte-compatible. New edge-axis records add `edgeRef`, an ordinary versioned
semantic reference (`{primary:{bodyId,elementId,kind:"edge"},intent:{version,…},anchor}`),
and duplicate that object at `inputs[0]`. When `edgeRef` is present it is
authoritative: the worker resolves it through the partition/descriptor ladder and
never falls back to the snapshot-ordinal `edgeId`. Its `primary.bodyId` MUST equal
the legacy `bodyId`; a malformed, foreign, or curved axis is named refused, while
missing/deleted/ambiguous typed edges surface `NeedsRepair` with refId
`<opId>.input0`. Repair writes `edgeRef.primary` and the legacy `bodyId`/`edgeId`
together. This is additive; old readers may continue to use the legacy pair.

- **The profile must lie on ONE side of its axis** (kernel-hardening WP-E,
  2026-09-02). A profile that crosses the axis sweeps through itself: OCCT builds
  the figure-8 solid, `BRepCheck` accepts it face by face and its volume is
  positive. The worker classifies the whole profile BOUNDARY against the axis in
  the profile plane BEFORE any kernel work — every edge's endpoints plus the
  analytic extrema of Circle/Ellipse arcs (free-form curves sampled), since a full
  circle has one vertex and an arc's extremum lies between its endpoints — and
  refuses a crossing by name — top-level
  `OP_FAILED`, diagnostic `REVOLVE_PROFILE_CROSSES_AXIS` (`stage:"classify"`,
  evidence `{revolve:{minSignedOffset,maxSignedOffset,authoringResolution}}`).
  Touching the axis (an edge or vertex on it) is legal — it makes the degenerate
  pole edges of a shaft or a sphere. Pinned by
  `worker/tests/test_commit_tier_validation.cpp`.
- **Near-axis band (kernel audit 2026-11-11).** "On the axis" means within the
  on-axis tolerance `onAxisTolerance = Precision::Confusion() × (1 − 1e-3)`
  (≈ 9.99e-8 mm; the rounding guard keeps the band strictly below the distance at
  which OCCT's own on-axis and intersection tests disagree — exactly there
  `BRepPrimAPI_MakeRevol` dereferenced an empty extrema result and the worker died
  with SIGSEGV). A profile whose boundary reaches beyond that tolerance on BOTH
  sides crosses the axis and refuses `REVOLVE_PROFILE_CROSSES_AXIS` by any margin
  (it used to need the authoring resolution on both sides; smaller crossings fell
  through to a generic `Revolve operation failed` or the crash). Otherwise every
  boundary EDGE's true 3D closest approach to the axis line (closed form for a
  line; dense sampling + golden-section refinement otherwise, so an arc's INTERIOR
  minimum counts) must be either within `onAxisTolerance` or at least the
  authoring resolution (1e-3 mm, compared with a 1e-9 relative rounding slack so a
  gap authored exactly AT the resolution passes). An edge in between refuses
  `OP_FAILED` with diagnostic `REVOLVE_PROFILE_NEAR_AXIS` (`stage:"classify"`,
  evidence `{revolve:{minAxisDistance,onAxisTolerance,authoringResolution}}`)
  before any kernel work — never a snap. This replaces a published sub-micron
  bore (gaps 1e-5…5e-4 mm), a `GEOMETRY_INVALID` (≈2e-7…1e-6 mm) and the crash
  (±1e-7 mm). `REVOLVE_PROFILE_CROSSES_AXIS` evidence additionally carries
  `onAxisTolerance`. Pinned by `worker/tests/test_revolve_near_axis.cpp`.

**Sweep** (`op.sweep`) — bounded circular section on one analytic sketch path.

```json
// inputs: [] — sketch-region references are not semantic body references
{
  "sketchId": "section",
  "regionId": "r_0123456789abcdef",
  "regionIdentityVersion": 3,
  "regionAnchor": [0.0, 0.0],
  "pathSketchId": "path",
  "booleanMode": "NewBody"
}
```

- The section requires an explicit nonempty sketch and region identifier, with
  `regionIdentityVersion` 2 or 3. The shared exact-region/optional-anchor binding
  rules apply. Missing or legacy V1 region identity refuses with `OP_FAILED`;
  persisted records are not silently upgraded or rebound to the first region.
  Rust flattens the typed `SweepParams.profile` into these wire keys.
- The selected section must be one closed circular edge without holes. The path
  sketch must contain exactly one non-construction Circle or Ellipse, plus
  optional points. The sketch provides one closed analytic edge. An optional
  `pathRange` selects a bounded open interval on that same curve; arbitrary open
  sketch paths, chains, body-edge paths, splines, holes, extra parameters, nonempty semantic `inputs`,
  Boolean modes other than NewBody, and authored twist/scale/orientation options
  are unsupported. No inferred conversion or approximation substitutes for them.
- Omitted `pathRange` retains the existing closed-path semantics. A present
  value is exactly `{"startRadians": s, "endRadians": e}`: both finite,
  endpoints within [-2π, 2π], and 0 < e - s < 2π. Null, missing members,
  unknown members, reversed/equal/full-turn ranges and numeric overflow refuse;
  they never mean a closed path. For a Circle, parameter zero is the validated
  path sketch frame's X direction, with increasing parameter toward its Y
  direction. The worker re-expresses that same circle in this authored frame;
  OCCT's arbitrary global default axis does not define the interval. For an
  Ellipse, parameter zero is its authored positive major axis, including sketch
  frame and ellipse rotation, with the original increasing parameter direction.
  A negative-to-positive interval may cross the seam. No section-derived circle
  rephasing changes an explicit interval's basis.
  The section center and normal must match the point and tangent at `s`.
  Construction uses one directly bounded analytic edge and two end caps; it does
  not Boolean-trim a closed tube. Every interval must pass the unchanged
  publication checks; numerically indistinguishable endpoints may refuse even
  below a full turn. A small endpoint-center gap alone does not imply cap
  intersection. No fallback shifts endpoints or raises tolerances.
- `SweepParams.path_range` is optional in document schema 4 and uses the same
  `pathRange` object on OCW1. Existing closed records serialize it as absent.
  Earlier readers retain it in their existing extra map, while the earlier
  closed-only worker refuses the unknown parameter. A newer writer rejects a
  typed/extra `pathRange` collision rather than silently replacing either value.
  The OCW1 parser's existing duplicate-key behavior is unchanged; this extension
  does not claim new raw-JSON duplicate detection. Worker/hash negotiation and
  explicit unsupported/refusal behavior remain mandatory.
- Both sketches use finite rigid right-handed frames. Custom frames require
  origin, xAxis, yAxis and normal, with unit and orthogonality drift at most 1e-8.
  Named XY/XZ/YZ planes accept either the legacy absent basis or all four vectors
  matching their exact shared preset; partial or inconsistent bases refuse
  rather than being ignored. For a closed circular path, the authored section center
  chooses the radial seam: the worker re-expresses the same exact circle with
  that radial axis and an untrimmed full edge. The center must lie on that circle
  within shared authoring resolution. This avoids OCCT's arbitrary circle-axis
  default changing the meaning under a rigid transform. An ellipse currently
  requires its positive-major-axis start when `pathRange` is absent; explicit
  bounded intervals instead use their specified start in the original basis.
  The section normal must be parallel or antiparallel to the tangent at the
  admitted seam within `Precision::Angular()`.
- With path major/minor radii a >= b and section radius r, all radii must be
  finite and exceed authoring resolution. Require r + resolution < b*b/a to
  exclude the path's local curvature singularity. This is a bounded geometric
  admission rule, not general self-intersection or contact simulation.
- Construction uses the fixed Frenet mode of `BRepOffsetAPI_MakePipeShell`,
  with circular section and no user twist/scale. Its approximation controls are
  1e-7 mm positional/boundary and 1e-2 radians angular; these do not relax shared
  authoring or publication precision. Failure to close a valid single outward
  solid refuses. Shared Tier B commit/Tier A interactive-preview publication,
  checked MESH1, existing resource caps and cancellation remain mandatory.
- Missing finalized sketches refuse with `REF_UNRESOLVED`. Malformed/nonfinite
  data, mismatched frames, curvature violations and failed construction refuse
  with `OP_FAILED`. Unsupported modes refuse with `UNSUPPORTED`. An empty legacy
  Sweep payload remains unsupported. No refused operation publishes body events
  or topology claims. ExecutePlan prepares privately; AcceptPrepared and preview
  retain the existing session/epoch/base/snapshot fences.
- NewBody creates deterministic `body_<opId>` with certified births only. No
  profile/path-to-output face correspondence is inferred. Missing downstream
  identity proof follows the existing repair contract; editable sketch inputs
  do not establish arbitrary surface lineage. General Sweep and spline/native
  authoring remain separate ONECAD-386/427 acceptance work.

**Loft** (`op.loft`) — bounded solid NewBody through ordered sketch regions.

```json
// inputs: [] — sketch-region references are not semantic body references
{
  "profiles": [
    { "sketchId": "sk_1", "regionId": "r_0123456789abcdef", "regionIdentityVersion": 3,
      "regionAnchor": [5.0, 5.0] },
    { "sketchId": "sk_2", "regionId": "r_fedcba9876543210", "regionIdentityVersion": 3,
      "regionAnchor": [2.5, 2.5] }
  ],
  "isSolid": true,
  "isRuled": false,
  "booleanMode": "NewBody"
}
```

- `profiles` MUST contain 2..32 sections, each resolving to one closed planar
  sketch-region wire without holes. The array order is authoritative; no sorting
  occurs. All section planes MUST be parallel, with strictly monotone distinct
  offsets in either direction. Repeated sketch-region pairs, coincident planes,
  nonmonotone order, degenerate profiles and nonfinite data refuse with `OP_FAILED`;
  a missing sketch refuses with `REF_UNRESOLVED`.
- Every entry requires a nonempty `sketchId` and `regionId`, using the same
  exact region resolution and optional `regionIdentityVersion`
  (2 or 3; absent retains legacy resolution), and optional `regionAnchor` policy as
  Extrude/Revolve via `build_profile_face`. These references stay inside
  `params.profiles[]`; they are neither flattened into singular params nor placed
  in `inputs[]`. Exact identity misses may rebind only through the shared unique
  containing-cell anchor policy and emit `REGION_REBOUND_BY_ANCHOR`.
- `booleanMode` defaults to `NewBody`, `isSolid` to `true`, `isRuled` to `false`.
  Only solid NewBody is supported. Boolean Add/Cut/Intersect, shell output,
  holes, open curves, point/vertex/body-face sections, guide rails, end conditions,
  nonparallel planes are outside this contract. Present advanced directives
  `sections`, `guideRails`, `guides`, `rails`, `spine`, `startCondition`,
  `endCondition`, `continuity` and `points` refuse even when empty.
  Explicit unsupported mode requests refuse with `UNSUPPORTED`; malformed values
  and unusable/open/point profiles refuse with `OP_FAILED`. No fallback geometry
  or Boolean substitution is permitted.
- Construction uses OCCT `BRepOffsetAPI_ThruSections(true, isRuled, 1e-6)`:
  `SetMutableInput(false)`, `CheckCompatibility(true)`, `SetSmoothing(false)`,
  chord-length parametrization, C2 continuity and maximum degree 8. Smooth
  (`isRuled:false`) uses the section approximation; ruled (`true`) connects each
  neighboring section pair with ruled surfaces. Automatic seam/orientation
  compatibility is the only seam policy; no user seam or tangency controls ship.
  Different section edge counts use OCCT compatibility splitting; rectangle to
  circle and triangle transitions are qualified in both modes. This does not
  establish arbitrary profile correspondence or expose stable seam identities.
  Existing pinned OCCT version/fingerprint fencing covers algorithm provenance.
- Before publication, the shared single-solid policy rejects empty, invalid,
  degenerate, excessive-tolerance or multiple-solid results. Commit uses Tier B;
  interactive preview uses the existing Tier A policy. Tolerances remain local
  and use the shared geometry precision policy; no global tolerance is changed.
  Cancellation uses the shared progress token and polls before/after construction
  and publication. Existing plan epoch/base-hash and preview snapshot fences apply.
- Success creates exactly `body_<opId>` with one `created` event. Authoritative
  NewBody history certifies every referenceable output face/edge/vertex as a birth
  through `created_body_history`; it makes no source-section correspondence claim.
  Preview runs the same constructor over scratch state and publishes no head
  changes. `PreviewOp` seeds every section from the authoritative sketch store;
  missing sections refuse rather than substituting the last active sketch.

Executable coverage: `worker/tests/test_loft.cpp`,
`protocol/fixtures/loft_basic.ndjson`, `protocol/fixtures/loft_refusal.ndjson`.

**Fillet** (`op.fillet`) and **Chamfer** (`op.chamfer`) — split ops sharing the
OneCAD-CPP `FilletChamferParams` shape (`mode` distinguishes; radius doubles as
chamfer distance).

```json
// Fillet params
{ "mode": "Fillet", "radius": 2.0, "edgeIds": ["el_…14", "el_…15"],
  "chainTangentEdges": true, "tangentClosureVersion": 1 }
// Chamfer params (equal-leg)
{ "mode": "Chamfer", "radius": 1.0, "edgeIds": ["el_…14"],
  "chainTangentEdges": true, "tangentClosureVersion": 1 }
// Chamfer params (two-distance, 2026-08-03 — Chamfer only, optional + skip-none)
{ "mode": "Chamfer", "radius": 1.0, "distance2": 2.5, "edgeIds": ["el_…14"],
  "chainTangentEdges": true, "tangentClosureVersion": 1 }
// Chamfer params (distance-angle, 2026-08-24 — Chamfer only, optional + skip-none;
// DEGREES. Mutually exclusive with `distance2`.)
{ "mode": "Chamfer", "radius": 1.0, "angleDeg": 30.0, "edgeIds": ["el_…14"],
  "chainTangentEdges": true, "tangentClosureVersion": 1 }
// Chamfer params (asymmetric with a PERSISTED reference face, kernel-hardening WP-F
// 2026-09-03 — optional + skip-none; ONE pair per tangent CONTOUR, keyed by an
// edge of that contour; the face's semantic ref rides inputs[] AFTER the edge refs)
{ "mode": "Chamfer", "radius": 4.0, "distance2": 1.0, "edgeIds": ["el_…14"],
  "referenceFaces": [ { "edgeId": "el_…14", "faceId": "el_…f7" } ],
  "chainTangentEdges": true, "tangentClosureVersion": 1 }
```

`edgeIds` entries are TopoKeys (snapshot-scoped) or `ElementId`s; the worker
resolves each through the ladder ([§10](#10-resolution-ladder)). The `inputs[]`
array carries the corresponding semantic refs (one per edge) supplying descriptor
+ anchor evidence — and, on a Chamfer carrying `referenceFaces`, one FACE ref per
pair AFTER the `edgeIds.length` edge refs (slot order below).

Fresh records store the full OCCT-authoritative contour closure returned by
`PrepareEdgeOp`, use Rust-minted `ElementId`s in `edgeIds`, and carry
`tangentClosureVersion:1`. Its absence identifies a legacy record: regeneration
keeps the historical seed-only behavior, and re-edit MUST NOT add the field.
Version 1 regeneration requires the current contour union to equal the stored
closure exactly, deduplicates the build to one seed per contour, and refuses
drift with diagnostic `EDGE_OP_TANGENT_CLOSURE_CHANGED` (top-level `OP_FAILED`,
never `NeedsRepair`). Fillet⇄Chamfer swaps preserve the stored closure and
version. `chainTangentEdges:false` means exact picks; authoring refuses
`chainMismatch` when OCCT would expand beyond them.

- `distance2` (Chamfer only, optional, skip-none): asymmetric two-distance
  chamfer — `radius` is the distance on the REFERENCE FACE of each contour (the
  face named by that contour's `referenceFaces` pair — see below; a contour
  without a pair halts `needsRepair`, never guesses), `distance2` on the other
  (`BRepFilletAPI_MakeChamfer` two-distance form). Absent ⇒ equal-leg,
  byte-identical to every existing document. A Fillet MUST NOT carry it.
  **Type-flip interaction (FILLET-CHAMFER-UNIFY W3)**: the sanctioned
  Fillet⇄Chamfer `updateOperationParams` swap requires field-identical params —
  a Chamfer carrying `distance2` is NOT flippable to Fillet (the edit is
  rejected with the standard allow-list reason) until `distance2` is cleared.
- `angleDeg` (Chamfer only, optional, skip-none): distance-angle chamfer —
  `radius` is the distance measured on the reference face (the SAME face
  `distance2` uses: the contour's `referenceFaces` pair; no pair ⇒ the same
  `needsRepair` halt), and `angleDeg` is the angle between the chamfer face and THAT
  reference face, measured in the material, in DEGREES
  (`BRepFilletAPI_MakeChamfer::AddDA`, which takes radians — the worker
  converts). On a 90° dihedral this makes `angleDeg: 45` exactly equal-leg and
  the far leg `radius · tan(angleDeg)`. The reference face is measured at the
  contour's seed edge — the paired edge (closure runs first). Absent ⇒
  unchanged. `angleDeg` and `distance2` are MUTUALLY EXCLUSIVE: a params object
  carrying both is refused by name, never resolved by precedence. A Fillet MUST
  NOT carry it. A Chamfer carrying it is NOT flippable to Fillet (same
  field-identity precondition `distance2` carries).
- `referenceFaces` (Chamfer only, optional, skip-none; kernel-hardening WP-F,
  2026-09-03): the PERSISTED answer to "which adjacent face is `radius` measured
  on". An array of `{ "edgeId": ElementId, "faceId": ElementId }` pairs, **exactly
  one per tangent CONTOUR** of the frozen closure, keyed by ANY edge of that
  contour (`edgeId` MUST be an entry of `edgeIds`; duplicate `edgeId`s are refused
  at authoring). Array order carries no meaning. `faceId` is the Rust-minted id of
  a face the frontend promoted through §7.5 from the
  [`PrepareEdgeOp`](#prepareedgeop) `adjacentFaces` list of that edge.
  **Slot order is NORMATIVE:** the `inputs[]` array carries the edge refs first
  (`inputs[0..N)`, `N = edgeIds.length`, unchanged) and then one face ref per pair
  in `referenceFaces` order (`inputs[N + i]`); a face ref's `refId` is therefore the
  positional `<opId>.input<N+i>` every other typed ref uses. A face ref MUST carry
  the same evidence an edge ref carries (`primary` with `kind:"face"` on the SAME
  body, frozen `intent.descriptor`, and an `anchor` — without the anchor two
  congruent faces tie and the ref is `NeedsRepair` on every replay). That evidence
  MUST is enforced at AUTHORING by `EditSession`'s edge-op validation
  (`crates/onecad-core/src/edit/session.rs` `validate_edge_op_distances`
  / `validate_fillet_lockstep`, the same functions that refuse `distance2` on a
  Fillet); the worker accepts whatever evidence a ref carries and simply binds it
  through the ladder, so a fixture may send a bound `elementId` alone. The worker
  resolves each face ref through the §10 ladder exactly like an edge ref; a face
  the ladder cannot bind is a §9 `NeedsRepair` item for that ref (never a guess,
  never the ordinal rule).
  **Worker rules after resolution** (each refused by name as a top-level
  `OP_FAILED` step with ONE `diagnostics[]` entry `{ severity:"error", code, message,
  stage:"resolve", evidence:{ chamfer:{ … } } }`, the head untouched). A contour
  WITHOUT a pair is never a refusal: it halts `needsRepair` with the op-built §9
  `legacyReferenceFace` item described under the legacy rule below (a partially
  repaired multi-contour record therefore converges one pick at a time instead of
  dead-ending in `OP_FAILED`):
  - the pair's edge MUST resolve to an edge of the closure and the face MUST be
    adjacent to it (`TopExp::MapShapesAndAncestors` edge → faces on the
    PREDECESSOR shape); else `CHAMFER_REFERENCE_FACE_NOT_ADJACENT`, evidence
    `{ chamfer: { edge: "<edge ElementId>", face: "<face ElementId>" } }`;
  - two pairs on one contour MUST resolve to the SAME face (`IsSame`); else
    `CHAMFER_REFERENCE_FACE_CONFLICT`, evidence
    `{ chamfer: { edge: "<edgeId of the second pair>", face: "<its faceId>" } }`.
  **The paired edge IS the contour's seed**: the kernel measures `radius` on the
  resolved face at the paired edge (`Add(d1, d2, edge, face)` / `AddDA`), so the
  seed no longer depends on any ordinal. REQUIRED on NEW records whenever
  `distance2` or `angleDeg` is present (`AddOperation`, and an
  `UpdateOperationParams` that INTRODUCES the asymmetry or changes `edgeIds`,
  including a Fillet→Chamfer flip that lands on an asymmetric chamfer — the same
  command MUST author the pairs) — enforced at the same authoring point named
  above (`validate_edge_op_distances`, the ADD, UPDATE and `EditOperationInput` entry
  paths); a scalar edit on a record that lacks the field keeps it lacking (repaired
  via §9, below). An edit MUST NOT CLEAR pairs a record already carries while it stays
  asymmetric — that is a silent regression to the legacy shape, so it is refused by
  name; clearing them TOGETHER with `distance2`/`angleDeg` is the legal path. Load/save
  never validates. An equal-leg chamfer has no reference face and MUST NOT carry the
  field: Rust refuses it at authoring, and a worker that nevertheless receives it on
  an equal-leg Chamfer IGNORES it entirely (no adjacency, coverage or agreement
  check), exactly as it ignores `distance2` on a Fillet. A Fillet MUST NOT carry it
  (Rust refuses at authoring; the worker ignores it on a Fillet, and the ownership
  gate accepts a face primary only in a Chamfer's trailing slots `≥ N` — a Chamfer
  whose `edgeIds` is missing or not an array has no trailing slots and every face
  primary is refused).
  **Legacy rule (asymmetric records WITHOUT the field) — there is none.** The
  historical choice (the adjacent face with the smaller resolved face ordinal,
  measured at the contour's smallest-ordinal edge) is what mirrored the legs
  silently (measured 2026-09-03: a Ø6 hole in an end wall of a 40×20×10 box
  reorders the face map and moves the 4 mm leg from the wall to the top face;
  volume, face count and the removed wedge are identical), and no evidence of the
  intended face was ever persisted, so a worker at this build id MUST NOT apply it
  in any lane: an asymmetric Chamfer halts `needsRepair` for EVERY contour without a
  pair — a pre-WP-F record on its first regen under this build (open, import,
  recovery, undo/redo, a preview, an edit), and a partially typed record on the
  contours still missing a pick — independent of `editedFrom`. (A per-plan gate was
  tried and rejected 2026-09-04: `ToEnd(0)` lanes all claim `editedFrom: 0`, while
  `RevertToEnd` and `RegenToStep` omit the claim, so a record that halted after an
  upstream hole would have silently replayed the ordinal rule against the permuted
  map on REDO or a timeline scrub. Deterministic `NeedsRepair` beats a silent wrong
  bind.) The user answers each halt with one pick and the record gains the typed
  ref for good; a document whose asymmetric chamfers were saved before this build
  therefore reopens with one repair item per such contour — the recorded migration
  path. Item shape, one per uncovered contour in contour order: `refId`
  `<opId>.input<N+i>` — the slot the created pair will occupy, `i =
  referenceFaces.length + k` with `k` the item's index among the uncovered
  contours (informational: Rust APPENDS a created pair whatever `i` says, so
  repairing out of order converges) — `reason: "legacyReferenceFace"`,
  `elementId: ""` (a reader MUST treat `""` and an absent `elementId` alike),
  `ladderFailed: "descriptor"` (the closed level enum; the `reason` token is the
  discriminator — no ladder ran), `seedEdgeId` = the ElementId of the contour's
  smallest-ordinal edge (the edge the repair pairs the chosen face with), `anchor`
  = that edge's anchor, `candidates` = that edge's adjacent faces (ordinal order,
  `score` 0.5 each, `margin` 0.0 — a deliberate tie: the user MUST choose; a free
  edge yields no candidates), `uiLabel` naming the chamfer. Rust repairs such an
  item by CREATING the pair (`EditOperationInput` on the empty slot — see §9); the
  record then carries the typed ref and never halts for that contour again. Absent
  ⇒ hash-neutral (frozen serde form); present ⇒ a regen input in the planner hash.
  **Records without `tangentClosureVersion: 1`.** A non-v1 chamfer has no frozen
  closure and executes seed-only, one reference face per resolved EDGE (see
  `tangentClosureVersion` above — re-edit MUST NOT add the field). On such a record
  `referenceFaces` is keyed per EDGE: exactly one pair per `edgeIds` entry, and the
  `legacyReferenceFace` halt (every lane, as above) emits one item per uncovered `edgeIds` entry with
  `seedEdgeId` = that edge and `refId` `<opId>.input<N+i>` numbered as above.
  Authoring MUST NOT add `tangentClosureVersion` while adding pairs.

- `overflow` (Fillet and Chamfer, optional, skip-none) and `overflowVersion`
  (integer): **Overflow (Shapr3D Auto parity)**, 2026-11-01. `overflow` is
  `"none"` or `"auto"`; absent ⇒ `"none"`. Any other value is `OP_FAILED`
  `<Op> overflow must be "none" or "auto"`. `"auto"` REQUIRES
  `overflowVersion: 1` (an integer; anything else is `OP_FAILED` naming
  `overflowVersion`), and `overflowVersion` present while `overflow` is absent or
  `"none"` is `OP_FAILED` naming it. The NATIVE build always runs first; the
  overflow builder runs ONLY when the record opted in AND the native build failed
  with `OP_FAILED` or `GEOMETRY_INVALID` (never on `needsRepair` or cancellation)
  on exactly one resolved seed edge. It builds the blend where it is larger than
  an adjacent face: the narrow face is CONSUMED and the next face is TRIMMED.
  Fillet = cliff-edge (a circle of radius `radius`, G1 to the surviving support,
  through the far edge of the consumed face); Chamfer = extended-plane (the
  planar chamfer extended over the cliff face). Phase-1 eligibility: ONE straight
  convex edge, two planar 4-sided support faces, planar end caps perpendicular to
  the edge, exactly one support consumed, dihedral within 20°–160°; a
  distance-angle chamfer is unsupported. A two-distance chamfer measures `radius`
  on the bound reference face. A refusal returns the native failure with an
  `EDGE_OP_OVERFLOW_UNSUPPORTED` error diagnostic (§7.2); a success publishes a
  `FILLET_OVERFLOW_TRIMMED` / `CHAMFER_OVERFLOW_TRIMMED` warning and history in
  which the consumed face is deleted and the surviving support continues as a
  successor. Records without the field replay native-only, byte-identical to
  every existing document.

Fillet execution is constant-radius only. `radius` MUST be finite and at least
`1e-3` mm. The worker MUST NOT clamp it or retry with a different radius. OCCT
contours are authoritative: duplicate requested edges on one contour are built
once, and every requested edge MUST belong to a known contour. A successful
contour MUST retain a constant law equal to the requested radius. Publication
then independently measures builder-history-derived blend faces inside the actual
result: at least two measurable support boundaries, interior curvature samples,
section radius within the scale/conditioning budget, and G1 tangency within its
angular budget. Missing evidence is UNKNOWN and therefore refused.

- **Two blend classes, two budgets (kernel-hardening WP-G, 2026-09-06).** Every
  builder-generated blend face is classified by its surface type after
  unwrapping a trimmed surface: plane / cylinder / cone / sphere / torus ⇒
  **analytic** (OCCT's KPart blends, exact by construction); B-spline / Bézier /
  other ⇒ **approximated** (OCCT walked the blend and fitted a surface within
  its own approximation tolerance). A contour is approximated iff any of its
  blend faces is. Evidence gains `blendSurfaceClass` (`"analytic"` |
  `"approximated"`), `approximationTolerance` (the largest `BRep_Tool` tolerance
  OCCT assigned to the approximated blend FACES themselves — never their edges
  or vertices, which are shared with the support faces and would let a coarse
  input inflate the number; 0 for analytic) and `maxContourVertexValence`.
  Classification, measurement and budget are all PER CONTOUR: each contour is
  judged on its own blend faces, so an analytic contour beside an approximated
  one in the same op is never judged by the other's budget.
  - EVERY contour is measured against the EXACT budgets first: section radius
    within `max(1e-9, |r|·1e-9) + coordinateMagnitude·1e-14`, tangency within
    `1e-9 rad` (+ conditioning). A contour that passes them publishes with NO
    warning whatever its representation — a B-spline blend that is exact to
    machine precision (OCCT produces them: the kernelbench cylinder–cylinder
    family measures 6e-16 on B-spline faces) is exact, and the class must never
    widen a budget that the geometry already meets. An ANALYTIC contour that
    fails them refuses exactly as before. Nothing here changes for exact
    geometry.
  - Only an APPROXIMATED contour that FAILS the exact budgets proceeds to the
    adaptive budget below, which follows what the measured quantities ARE,
    evaluated in this exact order with `tol` = `approximationTolerance` (faces
    only, as defined above) and `res` = the authoring resolution (the CONSTANT
    1e-3 mm, `GeometryPrecisionContext::authoring_resolution()`). The section
    residual is CURVATURE-derived (`|1/κmax − r|`, a second derivative of the
    fitted surface) and scales as `tol / h²`, not as `tol` — measured on OCCT
    8.0.1 the residual is 39× and 247× the face tolerance while the surfaces
    sit within 5e-5 mm of the exact blend — so no positional multiplier can
    describe it; the honest budgets are one positional bound on the fit and one
    radius-relative bound on the section:
    1. `tol > res` refuses `FILLET_BLEND_TOO_COARSE` (top-level
       `GEOMETRY_INVALID`): OCCT fitted the blend coarser than the authoring
       resolution — not a fillet for any print or machining purpose.
    2. `profileBudget = min(|r| · kRelSection, kSectionCeiling)` with the
       NORMATIVE constants `kRelSection = 0.01` (1 % of the radius) and
       `kSectionCeiling = 0.05 mm`; a section residual above it refuses
       `FILLET_BLEND_TOO_COARSE` — the surface's curvature says it is not a
       fillet of that radius. (Measured margins 10× and 3.5× on the two probe
       cases; a B-spline blend's curvature wobble of 0.1–0.3 % is invisible to
       printing or machining, a 1 % wobble is not.)
    3. `tangencyBudget = min(max(1e-9, kTangencyFactor · tol / |r|), 1e-2 rad)`
       with `kTangencyFactor = 4` (measured G1 errors are 0.49 and 0.42 of
       `tol/|r|`, so the factor carries an 8× margin); a boundary G1 error above
       it refuses `FILLET_SEMANTIC_CHECK_FAILED`.
    These three constants are normative kernel constants of this section; a
    change to any of them is a §14 entry with a new measurement.
    A step whose contours are all inside their budgets PUBLISHES; when at
    least one contour needed the adaptive budget the step carries ONE `warning`
    `FILLET_BLEND_APPROXIMATED` (`stage: "publication"`, once per step, not
    per contour; a step whose approximated contours all met the exact budgets
    carries none) whose evidence is the existing `blendEvidence`
    object (the same keys the failure path already emits —
    `maximumSectionRadiusError`, `allowedSectionRadiusError`,
    `maximumTangencyRadians`, `allowedTangencyRadians` — plus the new
    `blendSurfaceClass`, `approximationTolerance`, `maxContourVertexValence`,
    and the two COUNTS `approximatedContours`, `approximatedBlendFaces`);
    `blendEvidence` therefore rides the SUCCESS path too from this build, and
    a refusal's `blendEvidence` carries the same class keys. The
    warning repeats on every regen and never clears by itself — the geometry is
    what it is; it is information, not an action.
  - SCOPE: the adaptive budget applies to FILLET PUBLICATION only, as a NEW call
    site. `fillet_section_radius_limit` / `fillet_tangency_limit` keep their
    exact form for every other consumer — the OffsetFace blend, blend
    recognition and reconstruction — none of which widens.
  - Vertex valence is EVIDENCE, not a refusal: a valence-5 rib corner rounds at
    residual 0 on this kernel (measured 2026-09-04); an end OCCT cannot contour
    keeps its own `FILLET_CONTOUR_INVALID`.
  *Reason (measured red-first 2026-09-04 on the shipped kernel, probe
  `worker/tests/test_fillet_acceptance_envelope.cpp`):* a Ø20 boss on a Ø40
  shaft (r = 2) and a Ø20 cylinder cut by a 30° plane (r = 1) were REFUSED at
  section residuals 1.97e-3 and 2.87e-3 mm against allowances of 2.0e-9 and
  1.0e-9 — six orders of magnitude, no continuum with the analytic cases at
  2.2e-16 — while bare `BRepFilletAPI_MakeFillet` built both; every
  boss-on-cylinder and oblique-rim fillet a daily-driver part needs refused
  (finding fillet-chamfer-1). The 1e-9 gate was an analytic-vs-walked
  discriminator, not a quality gate.
- **Range analyzer remnant floor (WP-G).** A probe of `AnalyzeEdgeOpRange`
  (§7.6) whose built result carries a face of area below `res²` or an edge
  shorter than `res` (the 1e-3 mm authoring resolution) is classified as a
  NON-success (`remnant`), exactly like any other non-success probe: it never
  advances `bestKnownMax`, never joins a `feasibleInterval`, and is the
  `provenUpperBound` candidate the existing rule already names — so every §7.6
  invariant (`feasibleIntervals[last].upper == bestKnownMax`,
  `provenUpperBound` = the smallest non-success above it) holds unchanged. The
  §7.6 result gains the OPTIONAL top-level `remnantFloorHit: true` and
  `remnantFloorMeasure: { "kind": "face" | "edge", "value": <mm² | mm>,
  "radius": <the probe> }` when any probe was so classified (finding
  fillet-chamfer-2: the clamp used to steer onto 0.5 µm remnant faces Tier B
  does not catch). Because `AnalyzeEdgeOpRange` classifies with the tier a
  commit uses, the two-class fillet budget above moves its bounds too: an
  approximated blend inside its budget is now a success probe.
- **Chamfer parity (WP-G).** Chamfer commits at Tier B with the same output
  tolerance ceiling as Fillet (`max(0.001 mm, 2 × inputMaxTolerance +
  0.000001 mm)`) and refuses an OCCT partial result by name
  (`CHAMFER_INVALID_RESULT`, top-level `GEOMETRY_INVALID`) instead of publishing
  it — a "partial result" being a build that reports done but has a contour
  with no blend surface (`NbSurf` 0) or with edges that generated no face; a
  build that is NOT done stays the plain `OP_FAILED` refusal, exactly as
  Fillet's does (`GEOMETRY_INVALID` is reserved for a result that exists and
  fails audit). (A `distance2` or `angleDeg` on a FILLET record was already refused at
  authoring — unchanged.)
  The three constants replace the draft's single `kApproxFactor`: the draft
  formula `max(k · tol, res)` was measured unsatisfiable under its own `k ≤ 8`
  cap (the residual is curvature-derived), which is exactly what the cap was
  for — the measurement, not the constant, moved.

Before publication, Fillet rejects null/invalid/non-single-solid/non-positive
results, self-interference, OCCT partial results, and `BadShape`. Shape audit
evidence records solid count, volume, self-interference count, and per-kind
input/output maximum tolerances. Output tolerance is capped at
`max(0.001 mm, 2 × inputMaxTolerance + 0.000001 mm)`; exceeding that owned
budget refuses publication. Tolerances are measured and gated, never silently
inflated or rewritten.
`Simulate()`/`Sect()` are characterization tools only and never production
acceptance gates. Kernel refusals retain top-level `OP_FAILED` or
`GEOMETRY_INVALID` and attach bounded `FILLET_*` diagnostics through §8.

**Hole** (`op.hole`) — machined hole on a planar face: simple / counterbore /
countersink, parametric as ONE feature. Added 2026-08-03 (WP-C T3).

```json
// inputs: [ semanticRef(host body), semanticRef(host face) ]
// params
{ "targetBodyId": "body_1",
  "face": { /* ElementRef: elementId/topoKey + descriptor/anchor evidence */ },
  "point": [25.0, 10.0, 30.0],
  "holeType": "counterbore",
  "diameter": 5.5, "depth": 20.0,
  "cbDiameter": 9.5, "cbDepth": 5.4,
  "csDiameter": null, "csAngleDeg": null,
  "resultPolicyVersion": 2 }
```

- `point` — world-space hole center, frozen at authoring; MUST lie on the
  resolved face (worker re-projects onto the face plane and fails loudly past
  1e-3 mm). Axis = the face's inward normal (−outward) at `point`.
- `holeType` ∈ `"simple"` | `"counterbore"` | `"countersink"`; `depth` is a
  scalar or `null` = through-all (ray-extent + margin, ToNext-style bounded).
  `cb*` REQUIRED iff counterbore (cbDiameter > diameter); `cs*` REQUIRED iff
  countersink (csDiameter > diameter; csAngleDeg ∈ {82, 90, 100, 120}).
- Tool solid = drill cylinder (+ cb cylinder / cs cone seated at the face) cut
  from the host: lineage = `modified` on `targetBodyId`, nothing minted.
- `resultPolicyVersion` is absent on legacy records and literal `2` on all fresh
  authoring. Absence preserves the frozen split-host residual. V2 requires the
  modified host to remain exactly one connected solid; a severing cut returns
  top-level `OP_FAILED` plus diagnostic `HOLE_DISJOINT_RESULT`, with no lifecycle
  event. `3` is V2 publication plus ordered `points` (below). Any other present
  version similarly carries diagnostic `UNSUPPORTED_HOLE_RESULT_POLICY_VERSION`;
  it is never read as legacy.
- Failures recoverable `OP_FAILED`: non-planar resolved face, point off face,
  drill deeper than through-all extent is fine (clamped = through), cb/cs
  invariant violations, OCCT boolean failure — all name the reason.
- Standard-size TABLES (M-series clearance, SHCS counterbores, DIN 74
  countersinks, ISO 261 coarse pitch) are a FRONTEND concern — the dimensional
  params always carry raw mm, and a table revision therefore never re-cuts an
  existing document. The one thing a record keeps FROM a table is `thread`
  below, which persists the RESOLVED facts (not a lookup key): the worker reads
  no table for a hole.
- `thread` (OPTIONAL) — a tapped hole. **Presence-discriminated and orthogonal
  to `holeType`**: absent is an unthreaded hole and is BYTE-IDENTICAL to every
  record written before this field existed, so no hash and no fixture moves.
  Right-hand single-start only in V1; there is no handedness field, and adding
  one later is additive.

  ```json
  "thread": { "standard": "ISO261", "designation": "M6x1",
              "majorDiameterMm": 6.0, "pitchMm": 1.0,
              "depthMm": null, "detail": "cosmetic" }
  ```

  - **`params.diameter` IS the drilled hole**, threaded or not. For a tapped
    hole the frontend fills it with the TAP-DRILL diameter (ISO 261: major −
    pitch), exactly as it already fills a clearance diameter from ISO 273. The
    worker's geometry is unchanged and reads NOTHING from this block: the drill,
    the `cb*`/`cs*` seats, the `cbDiameter > diameter` invariant, the tool solid
    and the cut are bit-for-bit what an unthreaded hole of the same `diameter`
    produces. A threaded hole is an unthreaded hole plus metadata.
  - `standard` ∈ `"ISO261"`. `designation` is the display/BOM label (e.g.
    `"M6x1"`), ≤32 bytes, never a lookup key.
  - `majorDiameterMm` is a plain number; `pitchMm` and `depthMm` are scalars
    (§4) and are expression-drivable. `depthMm: null` means the thread runs the
    full hole depth. These are RESOLVED FACTS persisted at authoring so a later
    table revision cannot silently re-cut the document.
  - Rust is the single writer and refuses at authoring: a non-`"ISO261"`
    `standard`, an empty or oversized `designation`, a non-finite or
    non-positive `majorDiameterMm`/`pitchMm`/`depthMm`, a `majorDiameterMm`
    above 1000 mm, and `pitchMm >= majorDiameterMm`. The worker does NOT
    re-check any of them — they are provenance it never consumes, the same line
    §7.3 `PlaceComponent` draws between a `document` source's `params` and
    `profile`'s `params.length`.
  - `detail` ∈ `"cosmetic"` | `"simplified"` | `"modeled"` — the SAME vocabulary
    as `PlaceComponent.source.params.thread_detail`, so one word means one thing
    on this wire. **Only `"cosmetic"` is implemented.** The worker DOES check
    this one, because a `detail` it cannot honour must never be answered with a
    plain hole and a success: `"simplified"`/`"modeled"` refuse with a
    recoverable `OP_FAILED` carrying `detail.diagnostics[].reasonCode`
    `HOLE_THREAD_DETAIL_UNSUPPORTED`, and an unknown or absent `detail` beside a
    present `thread` refuses with `HOLE_THREAD_DETAIL_UNKNOWN`. The §8 top-level
    `error.code` taxonomy is closed and does not grow.
  - Export is unchanged: a cosmetic thread is annotation, so STEP/STL/3MF carry
    the drilled geometry and nothing else. `resultPolicyVersion` is untouched —
    it governs solid-count publication at `2`; at `3` it also enables `points`.
- `points` (OPTIONAL; ONECAD-361, added 2026-10-21) — ordered multi-hole
  placement on the ONE shared host face. Every hole uses the record's params;
  holes on different faces are separate Hole features.

  ```json
  "point": [-5.0, 5.0, 10.0],
  "points": [ { "id": "6f1c…", "at": [-5.0, 5.0, 10.0] },
              { "id": "a03e…", "at": [-5.0, 15.0, 10.0] } ],
  "resultPolicyVersion": 3
  ```

  - `points` present ⇔ `resultPolicyVersion: 3`; absent on every legacy/V2
    record, which stay byte-identical. Hole `k` is `points[k]`. `id` is
    Rust-minted (UUID v4), opaque to the worker, never reassigned to another
    placement of the record; removing a point shifts indices, never ids.
    `point` MUST equal `points[0].at` exactly (per-component numeric equality,
    so `-0.0` equals `0.0`) and exists for older readers; the worker reads V3
    geometry only from `points`.
  - Shape refusals (preflight, before any body is resolved): `points` beside
    version 2 or no version → `HOLE_POINTS_REQUIRE_V3`, evidence `{}` (never
    ignored); V3 without a `points` array → `HOLE_POINTS_MALFORMED`, evidence
    `{}`; an entry that is not `{id: string of 1..=64 bytes, at: [x, y, z]
    numbers}` → `HOLE_POINTS_MALFORMED`, evidence `{pointIndex}`; size outside
    1..=64 → `HOLE_POINTS_COUNT`, evidence `{count}`; a repeated `id` →
    `HOLE_POINT_ID_DUPLICATE`, evidence `{pointIndex}` (the later entry); a
    present `point` ≠ `points[0].at` (numeric compare) → `HOLE_POINT_MISMATCH`,
    evidence `{pointIndex: 0}`.
  - Per point, in index order, the `point` fence above: projection failure →
    `HOLE_POINT_UNPROJECTABLE`; more than 1e-3 mm off the face plane →
    `HOLE_POINT_OFF_FACE`; classifier OUT → `HOLE_POINT_OUTSIDE_FACE` (ON is
    allowed). Evidence `{pointIndex}`.
  - Spacing on the PROJECTED origins, pairs `i<j` in lexicographic order:
    `d < 1e-3` → `HOLE_POINTS_COINCIDENT`; `d < 2·toolRadius + 1e-3` →
    `HOLE_POINTS_OVERLAP`; evidence `{pointIndex, otherPointIndex, distanceMm,
    minDistanceMm}`. `toolRadius` is the widest radius of one hole's cutting
    tool: `max(diameter/2, cbDiameter/2` for a counterbore`, csDiameter/2 +
    kFaceOvershoot·tan(csAngleDeg/2)` for a countersink`)` with
    `kFaceOvershoot = 0.01` mm, because the countersink frustum starts that far
    outside the face. Rust authoring refuses with the same radius on the 3D
    distance between frozen points and a `3e-3` mm gap, so a pair Rust accepts
    is never refused by the worker's in-plane check. An expression-driven
    dimension edit that bypasses authoring validation is caught here.
  - All-or-nothing: every point passes the rules above before any tool exists.
    Then one tool per point (through-all measured per point), the disjoint
    tools compounded in `points` order, ONE Cut, ONE `modified` event, nothing
    minted — the success payload is the single-hole shape. V3 publication is
    V2's: exactly one connected solid over the whole result, else
    `HOLE_DISJOINT_RESULT`. A per-point tool build failure is
    `HOLE_TOOL_FAILED` with `{pointIndex}`; it is raised after the placement
    and spacing rules, before the Cut, and also reports `stage:"preflight"`
    (no body has changed yet).
  - Refusal shape: every V3 refusal above is top-level `OP_FAILED` with the
    diagnostic `{severity:"error", code:"OP_FAILED", message, stage:"preflight",
    reasonCode, evidence}` — no body event, predecessor untouched, §8 taxonomy
    unchanged. The pre-existing Hole diagnostics put their specific value in
    `code` (`UNSUPPORTED_HOLE_RESULT_POLICY_VERSION`, `HOLE_DISJOINT_RESULT`);
    consumers MUST read both `code` and `reasonCode`. Legacy/V2 point failures
    keep their exact messages and carry no diagnostic.
  - Per-hole identity. Each element the cut creates is attributed to the point
    whose tool contains it (its centroid lies within `toolRadius` of exactly
    that point's axis; the spacing rule makes this unique), and the worker's
    topology-owner ledger (FeaturePattern, above) records it as a Known claim
    `{producer: opId, slot: points[k].id}`. A shape whose sources agree on the
    producer but not the slot keeps the producer with no slot. `AcquireElementIds`
    (§7.5) adds `descriptor.originSlot: {recordId, slot}` for an element whose
    live claim is Known with a slot; Rust freezes that descriptor verbatim into
    the ref's `intent`. In generic input resolution and `ResolveRefs` (the §10
    descriptor stage those two paths run), a ref whose
    `intent.descriptor.originSlot` is present is scored ONLY against shapes
    whose live claim is Known with exactly that producer and slot: on those
    paths it binds its own hole or goes NeedsRepair (`no-candidates` when its
    hole is gone), never a congruent sibling. The step's min-cost assignment
    still spans slotted and unslotted refs together, so two refs never bind one
    shape. The op-internal ladders (Hole host face, Fillet/Chamfer intent-only
    fallback, sketch host reseat, Shell, OffsetFace, Extrude `ToFace`, Revolve,
    Gear, Component) do NOT narrow by slot; a ref reaching only those, or a ref
    without `originSlot`, has no per-hole guarantee beyond the ordinary §10
    gates. Refs without `originSlot` resolve exactly as before. Older workers
    ignore the member (descriptors parse leniently).
  - FeaturePattern transforms every `points[k].at` with the transform it
    applies to `point`, so `point == points[0].at` survives; an `originSlot`
    whose `recordId` is a selected source is rewritten to the instance's
    virtual opId.
  - Capability `op.hole.points` (Hello). There is no Rust plan/preview gate: an
    older worker refuses version 3 with `UNSUPPORTED_HOLE_RESULT_POLICY_VERSION`
    and can never drill only `point`.
  - Rust's canonical writer keeps one placement on a record without ids in the
    legacy shape (version untouched) and writes V3 for two or more placements
    or for any count on a record that already carries ids (a 1-point V3 record
    keeps its id). Upgrading a legacy record therefore also switches it to
    single-solid publication: a hole set that would split the host is refused
    with `HOLE_DISJOINT_RESULT` instead of keeping the legacy residual.

**Gear** (`op.gear`) — a fully parametric generated gear body. No sketch, no
host body: the op MINTS a new body from a typed parameter block and a
placement. Added 2026-08-14 (Gear Generator G1).

```json
// inputs: [ semanticRef(placement face) ]   — EMPTY for a frame placement
// params
{ "recipe": "involuteExternal",
  "placement": {
    "face":  { /* ElementRef: elementId/topoKey + descriptor/anchor evidence */ },
    "frame": null,
    "point": [25.0, 10.0, 30.0]
  },
  "involuteExternal": {
    "teeth": 20, "module": 2.0, "height": 5.0,
    "pressureAngleDeg": 20.0, "shift": 0.0,
    "helixAngleDeg": 0.0, "doubleHelix": false,
    "propertiesFromTool": false, "undercut": false,
    "backlash": 0.0, "clearance": 0.25, "head": 0.0,
    "sampleCount": 20,
    "axleHole": false, "axleHoleDiameter": 10.0,
    "offsetHole": false, "offsetHoleDiameter": 10.0, "offsetHoleOffset": 10.0
  }
}
```

- `recipe` selects which recipe block is non-null. **Every inactive recipe key
  MUST be spelled `null`**, never omitted — the same conditional-block contract
  `Hole`'s `cb*`/`cs*` fields carry, validated at all four trust boundaries
  (FSM → wire mapper → `edit/session.rs` → worker). `recipe` ∈
  `"involuteExternal"` in this version; the key set is versioned by this
  section, not by an addon (ADR-0002 — recipes are typed variants, never
  free-form strings, and no addon can register one).
- **Placement is EITHER a face or a frame, never both and never neither.**
  - `face` non-null: `point` is a world-space centre frozen at authoring and
    MUST lie on the resolved face — the worker re-projects onto the face plane
    and fails past **1e-3 mm**, the same fence `Hole` uses. The gear's axis is
    the face's INWARD normal (−outward) at `point`, so the body grows into the
    material side, and the op contributes exactly one `derive_inputs` entry.
  - `frame` non-null (`{origin, axis, xDir}`, all world-space): datum/world
    placement, frozen at authoring, no input refs, no reprojection. `xDir`
    fixes the gear's angular phase — which matters for a meshing pair, so it
    is carried explicitly rather than derived from the axis.
  - `point` is REQUIRED and is the body's centre in both modes; with a frame it
    MUST equal `frame.origin`.
- Angles are DEGREES with a `Deg` suffix, matching `Hole`'s `csAngleDeg`.
  Lengths are mm. `clearance`, `head` and `shift` are dimensionless
  coefficients (multiples of module) per gear-design convention, NOT lengths.
- **Lineage: `NewBody` mint.** `body_<opId>` (decision D1), one `created` body
  event, and an **empty element-map delta** — the op tracks no pre-existing
  element, so `apply_history` is not involved. Never `modified`; a `Gear` op
  has no target body to modify.
- **Referenceability is deliberately narrow.** Only the minted body's root id,
  the placement input, the BORE cylindrical faces (when the corresponding
  parameter is on) and the two planar CAPS carry referenceable identity. **Tooth
  flanks, tips, roots and fillets are NOT referenceable and MUST NOT be
  promoted**: their count and identity change with `teeth`, so a descriptor bound
  to "tooth 7's flank" is the silent-wrong-bind scenario §10's ladder exists to
  prevent. The worker refuses such a promotion by name rather than minting an id
  that will mis-resolve after the next parameter edit. A parameter edit that
  changes tooth count is an ordinary param edit (record identity preserved);
  downstream refs bound to the placement, a bore or a cap survive, and refs to
  anything else on the gear were never allowed to exist.
  - *Caps (amended 2026-09-04, kernel-hardening WP-I).* A cap's IDENTITY does not
    depend on `teeth` — there are always exactly two — only its boundary wire and
    area do, so a `teeth` edit moves the cap's §10 descriptor: a small edit
    auto-binds the SAME cap (the opposite cap is separated by `outward`, a wide
    margin), a large one is `NeedsRepair`; never a wrong cap. Refusing caps would
    forbid a sketch or a Hole on the hub face, which the tooth-identity rule was
    never about.
  - *The classifier is plan-derived and geometric (2026-09-04).* A body is a gear
    body when `body_<opId>` names a `Gear` op of the plan (decision D1 makes the
    mapping total; no per-body state to persist). On such a body a face is
    referenceable iff it is planar with its normal parallel to the gear axis (a
    cap), or cylindrical with its axis PARALLEL to the gear axis and of radius
    below the ROOT radius by at least the authoring resolution (`rootDiameter /
    2 − 1e-3 mm`, the same quantity the op's own bore-validity gate already uses;
    the band keeps the gear's own root-land cylinders, which sit exactly at the
    root radius, out of the allow-list on every build) — which covers `axleHole`,
    `offsetHole` (a parallel cylinder at a radial offset) and a counterbore, and
    excludes the root and tip cylinders and every flank; every other face — tooth
    geometry, a fillet, a hub chamfer — is refused. The rule is applied at the
    two paths that MINT or BIND an id on a gear body: `BindElementIds` (the mint;
    `AcquireElementIds` mints nothing and passes the pick through unchanged, so
    the by-name refusal a client sees at pick time is the Bind that follows it)
    and the §7.2 plan-step input resolution, where refused elements are REMOVED
    FROM THE CANDIDATE POOL before the §10 ladder runs — so a stored ref that
    names one halts with the ladder's own genuine outcome (`no-candidates` when
    nothing survives; `ambiguous` or `low-confidence` when the caps and bore
    survive and cannot match a tooth descriptor; `ladderFailed` `"descriptor"`)
    and the diagnostic below beside it, never a bind. The rule extends to EDGES
    and VERTICES of a gear body: one is referenceable iff EVERY face adjacent to
    it is — a bore rim, a bore–cap circle and a cap–counterbore circle stay
    referenceable; every edge of the tooth profile (the cap's outer boundary
    included) and every vertex on it is refused, with `evidence.kind`
    (`"edge"` | `"vertex"`) in place of `surfaceType`. A gear body SPLIT by a
    downstream op is no longer `body_<gearOpId>` and leaves the rule (recorded
    limit); a `PreviewOp` consults the head's gear map (a preview never mints a
    durable id). *The gear axis is the EVALUATED body's axis (2026-11-11).* It
    starts as the Gear op's own frame (`placement.frame.axis`, or for
    `placement.face` the derived cap normal) and is carried by every later step
    that only re-locates the body (`TransformBody` with `copy:false` — same
    shape, new placement), in plan order, so a cap of a gear rotated after it was
    built stays referenceable and its flanks stay refused, at every prefix, on a
    cold replay and across an incremental plan that does not itself name the
    Gear op (the head's tracked entry is inherited, never dropped).
  - *Refusal shape.* `BindElementIds`: terminal `resp` `ok:false`, `error.code`
    `REF_UNRESOLVED` (the class Bind already uses for an unknown body or
    TopoKey), `detail.bindingIndex` as on every Bind refusal, and
    `detail.diagnostics[0]` `{ "code": "REF_UNRESOLVED", "reasonCode":
    "GEAR_FACE_NOT_REFERENCEABLE", "evidence": { "bodyId", "topoKey",
    "gearOpId", "surfaceType" } }`; the head is untouched and nothing is minted.
    In an `ExecutePlan` the same `reasonCode` rides the halted step's
    `diagnostics[]` beside the §9 item.
- **Publication: `single_solid_policy("Gear", TierB)`** — the FULL audit,
  including self-interference via `BRepAlgoAPI_Check`. A generated profile is
  exactly where a bad parameter combination produces a plausible-looking but
  self-intersecting solid, so this op does not take the lighter tier.
- Failures are recoverable `OP_FAILED` / `GEOMETRY_INVALID` naming the
  parameter at fault: `teeth` below 3, a `teeth` or `sampleCount` that is not an
  integer (an integral float such as `20.0` is the same count; `20.9` is refused,
  never truncated — 2026-11-11), non-positive `module`/`height`,
  `pressureAngleDeg` outside (0, 90), a shift/clearance combination with no
  valid tooth depth, a bore that reaches the tooth roots, a flank that will not
  interpolate at the requested `sampleCount`, or a profile that will not close.
  A stale/unresolvable placement ref is `NeedsRepair`, never `Err`.
- **Bounds (kernel-hardening WP-I, 2026-09-04).** `teeth ∈ [3, 400]`,
  `sampleCount ∈ [2, 256]`, `height ≤ 1000` mm. Rust refuses at authoring; the
  worker refuses by name as a preflight `OP_FAILED` with
  `detail.diagnostics[0].reasonCode` `GEAR_PARAM_OUT_OF_RANGE` and
  `evidence: { "param", "value", "min", "max" }` (documented here in §7.3 prose,
  not the §7.2 publication table — the `HOLE_THREAD_DETAIL_*` precedent). The
  upper bounds are COST bounds: one B-spline is fitted per flank and the bore cut
  runs against `2·teeth` such faces, so `(400, 1024)` is jointly a liveness kill
  while each value alone is harmless. The gear build polls the cancel token once
  per tooth; the bore boolean itself remains uninterruptible (recorded).
- **`helixAngleDeg` ≠ 0 and `doubleHelix` = true are `UNSUPPORTED`** in this
  version (§8) — helical and herringbone gears need the Frenet sweep
  infrastructure scheduled for a later phase. The fields are present and
  round-trip so the payload does not change shape when that lands, the same
  forward-compatibility posture `Sweep` carries as `KnownOperation`
  variants.
- `sampleCount` is an ACCURACY knob (spline samples per curve segment), not a
  geometric parameter: it changes the fidelity of the flank approximation and
  therefore the body's topology, so it participates in the plan hash like any
  other parameter.

**Boolean** (`op.boolean`) — standalone body-body boolean. Field names from
OneCAD-CPP `BooleanParams` (`operation` ∈ Union/Cut/Intersect; distinct from the
`booleanMode` fused into feature ops).

```json
// legacy form — inputs: [ semanticRef(target body), semanticRef(tool body) ]
{ "operation": "Union", "targetBodyId": "body_1", "toolBodyId": "body_2" }

// array form (capability `op.boolean.tools`, ONECAD-362)
// inputs: [ semanticRef(target), semanticRef(tools[0]), …, semanticRef(tools[n-1]) ]
{ "operation": "Cut", "targetBodyId": "body_1",
  "toolBodyIds": ["body_2", "body_3"], "keepTools": true }
```

`operation` ∈ `Union` | `Cut` | `Intersect`.

**Tool set (normative).** A Boolean names its tools in exactly one of two
canonical encodings:

- **Legacy** `toolBodyId` — iff exactly one tool is consumed. Bytes, plan hash,
  evidence keys and fixtures are unchanged from before the array form.
- **Array** `toolBodyIds` (+ optional `keepTools`) — every other tool set. Writers
  MUST emit the canonical form: `keepTools` is written only when `true`, and a
  single consumed tool is written in legacy form. Readers accept the
  non-canonical `toolBodyIds:[a]` without `keepTools` and normalize it to legacy
  after applying the array rules below, so `toolBodyIds:[targetBodyId]` is refused
  and never read as a legacy self tool.
- `toolBodyId` and `toolBodyIds` together, neither, or `keepTools` beside
  `toolBodyId` are structural errors, and so is an explicit `null` for any of the
  three keys (a present key is never read as absent): the app refuses to load the
  record. The worker answers `OP_FAILED` for both fields, for `keepTools` beside
  `toolBodyId` and for a non-boolean `keepTools`; neither field is the historical
  missing legacy `toolBodyId` and keeps `REF_UNRESOLVED "Boolean tool body not
  found"`. `keepTools` must be a boolean.
- `toolBodyIds` holds **1..=32** entries (`BOOLEAN_MAX_TOOLS` / `kBooleanMaxTools`),
  all distinct, none equal to `targetBodyId`. In array form an empty, oversized,
  duplicate or self-referencing list is `OP_FAILED`; a legacy self tool keeps its
  historical `REF_UNRESOLVED "Boolean tool body not found"`. A tool the head does
  not hold is `REF_UNRESOLVED` naming the first missing id in order.
- **Order** is authored order: it fixes the `inputs[]` slots (`<opId>.input<1+i>`),
  the order of `deleted` events and the Intersect pre-combine order. Volume is
  order-independent for Union/Cut, but face ordinals and topology keys may differ
  with tool order, so a reorder edit can relabel elements.
- **Fence.** The array shape fences itself: a worker that predates it reads
  `toolBodyId` as absent and refuses `REF_UNRESOLVED`, so it can never consume a
  retained tool or ignore extra tools; an app that predates it refuses to open the
  document. Rust additionally refuses to send an array-form Boolean (`ExecutePlan`,
  `PreviewOp` and `PreviewPlan`) to a worker whose Hello lacks `op.boolean.tools`, with an
  attributable protocol error. In the file, ids are bare uuids; the wire layer
  rewrites every `*BodyIds` array element to `body_<uuid>`.

**Semantics.**

- **Union / Cut** run ONE builder: Arguments = `{target}`, Tools = the tool group.
  OCCT treats the group as its union, so overlapping tools are legal.
- **Intersect** is `target ∩ t0 ∩ t1 ∩ …` (common to ALL tools). The worker
  pre-combines the tools in order (auxiliary builders, discarded), then runs one
  final builder against the target for its history. Tools sharing no common solid
  refuse `BOOLEAN_EMPTY_RESULT` with evidence `precombine:true`.
- **Participation (array form, Union and Cut).** Every tool must contribute: a tool
  participates iff one of its faces leaves an image in the result that is an image
  of no target face and of no other tool. A face image two inputs share (a common
  sketch-plane base, a coincident wall, an identical tool) is evidence for neither.
  A tool covered by the target or by other tools (a Cut tool outside the target, a
  Cut tool nested inside another tool even when it shares that tool's walls or
  base plane, a duplicate tool, a Union tool inside the target) refuses the WHOLE
  op with `BOOLEAN_TOOL_NO_EFFECT`
  (`stage:"publish"`, evidence `{boolean:{operation,targetBodyId,toolBodyIds,
  keepTools,noEffectToolBodyId,toolIndex}}`, the first offender in order).
- **Union disjointness (array form).** Every result solid must hold target
  material — an image of a target face, or a target vertex strictly inside it
  (the target swallowed by the tools). Otherwise `BOOLEAN_DISJOINT_RESULT` with
  evidence `{boolean:{operation:"Add",targetBodyId,toolBodyIds,keepTools,
  targetSolids,solidCount,disjointToolBodyIds}}`, where `disjointToolBodyIds` lists,
  in tool order, the tools whose every image lies in such a solid. Both predicates
  read the one builder's history, so they are deterministic and cost no auxiliary
  boolean. The legacy form keeps its solid-count rule below.
- **Lifecycle.** Consumed tools (`keepTools` absent/false): after the target's
  events, one `{"kind":"deleted","bodyId":t}` per tool in `toolBodyIds` order, and
  their partition entries are dropped. Retained tools (`keepTools:true`) emit no
  event, keep their BodyRecord and partition entries, and appear in neither
  `changedBodies` nor `deletedBodies`. The kernel runs on copies of retained
  tools, so the result shares no face with a live tool and the target's MESH1
  does not depend on whether a tool was tessellated first. Tools never receive new ids; a single-solid
  result modifies the target in place, a multi-solid Cut/Intersect splits it into
  `body_<opId>:<k>` as below.
- **All or nothing.** Every refusal leaves the target and every tool intact with no
  lifecycle event; tools are resolved and validated before the kernel runs and
  removed only after publication succeeds. A FeaturePattern source Boolean in array
  form is refused (only `targetBodyId` is remapped per instance).

- A zero-solid `Cut` or `Intersect` is a recoverable `OP_FAILED`: the target and
  tool remain intact, no body lifecycle event or mesh is emitted, and the caller
  may revise the operation. Complete-consumption deletion is not implicit in this
  standalone operation. It carries diagnostic `BOOLEAN_EMPTY_RESULT`
  (`stage:"publish"`) with evidence
  `{boolean:{operation,targetBodyId,toolBodyId,solidCount:0}}` (array form:
  `toolBodyIds` + `keepTools` in place of `toolBodyId`), so a caller routes
  on the CODE rather than on message text — the §8 top-level value is the generic
  `OP_FAILED` every Boolean failure shares. Cross-track fixture:
  `protocol/fixtures/boolean_empty_refusal.ndjson`.
- A `Union` whose tool does not touch the target (the result holds more solids
  than the target did) is the same kind of recoverable `OP_FAILED`, carrying
  diagnostic `BOOLEAN_DISJOINT_RESULT` (`stage:"publish"`, evidence
  `{boolean:{operation:"Add",targetBodyId,toolBodyId,targetSolids,solidCount}}`):
  target and tool stay intact, nothing is consumed. It is never a split — a split
  is a Cut/Intersect outcome only (§7.2). Kernel-hardening WP-C, 2026-09-02.
- A `Cut` that removes no demonstrable material refuses under the shared **Cut
  effect policy** documented with Extrude above (`CUT_NO_EFFECT` /
  `CUT_VOLUME_INCREASED` / `CUT_VOLUME_UNMEASURABLE`, `stage:"publish"`), with
  `toolBodyId` (array form: `toolBodyIds` + `keepTools`) in the evidence beside
  `targetBodyId`. UX-2026-09-14 WP-1, 2026-09-15.

**Shell** (`op.shell`) — hollow a body, removing (opening) selected faces. Field
names from OneCAD-CPP `ShellParams`. Added M6a (see the [Changelog](#14-changelog)).

```json
// inputs: [ semanticRef(face) per open face — kind "face" ]
// params
{ "thickness": 2.0, "targetBodyId": "body_1",
  "openFaces": ["el_…7c", "el_…8d"],
  "faces": [
    { /* typed ElementRef for el_…7c: descriptor + anchor evidence */ },
    { /* typed ElementRef for el_…8d: descriptor + anchor evidence */ }
  ] }
```

- `thickness` is the (positive) wall thickness; the worker offsets **inward**
  (`BRepOffsetAPI_MakeThickSolid::MakeThickSolidByJoin(target, removed,
  −thickness, …)`, OneCAD-CPP parity). `thickness < 1e-3` ⇒ recoverable
  `OP_FAILED` ("Shell thickness too small").
- `openFaces` remains the ordered bare-`ElementId` compatibility field. `faces`
  carries the corresponding typed face refs (descriptor + anchor evidence).
  **Lockstep is normative:** a non-empty `faces` array has the same length and
  order as `openFaces`, and each `faces[i].primary.elementId` equals
  `openFaces[i]`; every typed primary is kind `face` and its `bodyId` equals
  `targetBodyId`. A mismatch fails closed before geometry. New authoring MUST
  persist non-empty `faces` and derive `inputs[]` from that same array.
- Absent or empty `faces` is accepted only as legacy compatibility and retains the
  historical bare-id resolution path. A reader MUST NOT invent descriptor/anchor
  evidence for such a record. Either path resolves on the predecessor snapshot
  through the partition binding and shared ladder ([§10](#10-resolution-ladder));
  unresolved or ambiguous ⇒ **NeedsRepair** ([§9](#9-needsrepair-payload)), never
  a guessed face. The result **replaces** the shelled body (id preserved; OCCT
  history folds into its partition).
- A resolved planar open face opens its entire edge-connected coplanar patch on
  that target body, including planar splits left by a Boolean. Candidates retain
  their original topology and orientation: only the same outward-oriented normal
  qualifies. Plane distances and normal angles are compared against the original
  seed using `GeometryPrecisionContext::semantic_length()` (mm) and
  `semantic_angular()` (radians); tolerances never accumulate along a patch.
  Disconnected coplanar faces, opposite-facing walls and noncoplanar neighbors
  are not added. Nonplanar selections open only the explicitly resolved faces.
  Overlapping patches are deduplicated. This does not unify or otherwise rewrite
  the input body, alter reference ownership, or invent additional persistent refs.
- If the kernel reports `BRepOffset_NotConnectedShell` after removing the selected
  opening, Shell refuses with `OP_FAILED` and the diagnostic
  `SHELL_DISCONNECTED_RETAINED_SKIN` at `stage:"construction"`. Removing a broad
  plate face around a raised boss can separate the retained boss skin from the
  plate skin. The message asks for an opening that keeps the remaining walls
  connected; changing thickness does not resolve this topology. Shell never
  silently opens another face, deletes the boss, or invents connecting material.
- Any other kernel construction failure keeps a message starting `Shell operation
  failed` and carries the diagnostic `SHELL_CONSTRUCTION_FAILED`
  (`stage:"construction"`, evidence `{shell:{offsetError}}` naming the
  `BRepOffset_Error`). A kernel result that BUILDS but is not a valid solid is the
  ordinary `GEOMETRY_INVALID` publication refusal. Known limitation of the pinned
  kernel: a through hole crossing the opening is refused above a body-dependent
  thickness. The 40×20×25 box with a Ø12 bore shells at t = 0.25, 1 and 1.5 from
  either end face and is `GEOMETRY_INVALID` at t = 2; a fillet-free 50×20×15 block
  with a Ø6.6 hole shells at t = 3.25 and fails construction
  (`SHELL_CONSTRUCTION_FAILED`) from t = 3.5; with an r = 2 fillet tangent to the
  opening as well, construction fails at every thickness measured (0.25 to 3). The
  predecessor stays intact.
- An inward shell always REMOVES material; a kernel result whose volume is not
  measurably below the input's (`minimumVolume`) is refused as unchanged
  (ONECAD-243). Face count is not the criterion: five openings on a box leave one
  thickened wall with the input's six faces, a valid result that publishes.
- Measured opening facts are NAMED in the message of the
  `SHELL_CONSTRUCTION_FAILED` refusal, the unchanged-body refusal and the
  `GEOMETRY_INVALID` publication refusal. Codes, `stage`, `reasonCode` and
  `evidence` are unchanged; a diagnostic's `message` mirrors the extended message.
  `SHELL_DISCONNECTED_RETAINED_SKIN` and a construction that throws are unchanged.
  The facts are measured only after the build failed, no-opped or was invalid; they
  never skip a build, and failing to measure them leaves the refusal as it would be
  without them. Two facts exist: an inner boundary of an open face whose adjacent
  wall lies on the material side ("crossed by a hole"), and a kept face meeting the
  opening tangent-continuously (normals within `semantic_angular()` at an edge
  midpoint; "tangent-continuous to a kept face"). Only a planar open face meeting a
  non-planar kept face tangent-continuously (the face beside a fillet) is stated as
  unsupported ("Shell does not support this opening"): the pinned kernel returns the
  body unchanged there at every thickness measured (t = 0.1 to 3). Every other fact
  keeps the advice to try a smaller thickness or a different opening, because it is
  thickness-dependent: see the holes above, and opening an r = 2 fillet face itself
  shells at t = 0.25 and 0.5 and is refused as unchanged from t = 0.75.

**OffsetFace** (`op.offsetFace`) — Shapr3D-style direct-modeling face offset:
selected face(s) move along their surface normals, adjacent faces extend/trim
(`BRepOffset_MakeOffset` per-face `SetOffsetOnFace`, mode Skin, boolean
Intersection=false, join `GeomAbs_Intersection`). Always MODIFIES `targetBodyId`
in place — never NewBody, never a body fan-out (>1 output solid ⇒ recoverable
`OP_FAILED`). V1 scope: planar + cylindrical operative faces. Added 2026-08-06.

```json
// inputs: [ semanticRef(face) per faceIds entry, in order; + semanticRef(opposite face) LAST iff distanceType == "Total" ]
// params
{ "faceIds": ["el_…a1", "el_…b2"],
  "primaryFaceIds": ["el_…a1"],
  "resultPolicyVersion": 3,
  "distance": 2.5,
  "distanceType": "Offset",       // Offset | Total | Radius | Diameter (default Offset)
  "chainTangentFaces": true,      // default true — authoring metadata (see below)
  "oppositeFaceId": "el_…c3",     // Total only, optional + skip-none
  "targetBodyId": "body_1" }
```

- `faceIds` mirrors Fillet's `edgeIds` discipline: entries are `ElementId`s (or
  snapshot-scoped TopoKeys pre-promotion), and `inputs[]` carries the
  corresponding TYPED semantic refs (descriptor + anchor evidence, one per face,
  same order) — the ladder ([§10](#10-resolution-ladder)) resolves each;
  unresolved/ambiguous ⇒ **NeedsRepair** ([§9](#9-needsrepair-payload)), never a
  guess. **Slot order is NORMATIVE**: operative faces in stored order, then the
  Total opposite face (when present) LAST — the Rust repair paths
  (`InputPath::OffsetFaceFace{index}` / `OffsetFaceOpposite`) and the frontend
  `inputPathFor` table mirror it.
- `resultPolicyVersion` + `primaryFaceIds` carry the user-picked DESIGN-face
  intent; `faceIds` remains the full frozen closure. Blend suppression/rebuild
  uses this distinction and must never infer a primary from closure geometry.
  The two fields are inseparable: absent version + absent primary ids is the
  legacy contract, a version outside `{2, 3}`, an empty primary set, duplicates,
  or non-subset ids are refused, and `primaryFaceIds` without a version is
  refused too. The version is the ONLY thing that differs between the two
  readings — the payload is otherwise identical, which is why the marshalling
  path treats 2 and 3 the same and only the kernel reads them apart.
- **`resultPolicyVersion:2`** — the plain sweep. `BRepOffset_MakeOffset` moves
  the whole operative set; a blend that happens to sit inside the closure is
  offset like any other face, which INFLATES it and drags its other support
  along.
- **`resultPolicyVersion:3` (2026-08-20)** — the BLEND-AWARE reinterpretation of
  the same stored pair. The blend-aware closure of `primaryFaceIds` partitions
  into `C_op ⊎ B ⊎ F` — the moving design faces, the recognized blends that
  depend on them, and the blend supports held fixed — and that partition MUST
  equal `set(faceIds)` **in both directions**. Stored-but-uncovered or
  covered-but-unstored ⇒ `OFFSET_FACE_CLOSURE_MISMATCH`. This is strictly
  tighter than V2's one-sided guard (which only checked that the tangent closure
  did not EXCEED the stored set): a stored operative set that no longer describes
  the body is a stale record, and a stale set must never quietly select a
  different set of faces. Each recognized cylindrical blend is then SUPPRESSED,
  the offset runs on the reduced body, and the blend is REBUILT at its measured
  radius, under a reproduction proof. **With no recognized blend in the closure
  the V2 path runs byte-identically** — V3 is not a different operation, it is a
  different reading that degenerates to V2 wherever there is nothing to preserve.
- **Fresh authoring emits `3`. A stored `2` executes as `2` forever.** There is
  no load-time migration and no in-place bump: the two versions produce different
  geometry from identical bytes, so silently re-reading an existing record would
  change what a document rebuilds to. Re-authoring 2 → 3 happens only when the
  user deliberately re-edits that feature, and the frontend announces it.
- **An AMBIGUOUS blend is TRAVERSED as a design face, not refused.** Where the
  sampled recognizer cannot certify a candidate — more than two G1 supports (a
  fully-filleted vertex region), or insufficient sample evidence — V3
  deliberately falls through to the V2 treatment for that face rather than
  refusing the whole operation. This is a recorded, deliberate fallthrough, not
  an oversight; revisiting it is queued for the adversarial corpus.
- **Malformed typed arrays are refused, never filtered.** A present `faceIds` /
  `primaryFaceIds` that is not an array, or that carries a non-string or
  empty-string element, fails `OP_FAILED` with diagnostic
  `OFFSET_FACE_MALFORMED_FACE_IDS`. Dropping the offending element instead would
  shorten the id list while `inputs[]` kept its length, silently pairing every
  remaining id with a NEIGHBOUR's evidence and reading the `Total` opposite from
  the wrong slot. For the same reason a PRESENT `inputs[]` must carry exactly the
  normative count (one per operative face, plus the Total opposite), and each
  typed slot's `primary.elementId` must equal the id it is paired with —
  otherwise `OFFSET_FACE_REF_MISMATCH`. An absent or empty `inputs[]` stays legal
  (the partition-tracked rung needs no typed evidence), and a pre-promotion
  `"f:N"` TopoKey is not an `ElementId`, so it is exempt from the equality check.
  The worker enforces all of this independently of Rust: it is a trust boundary,
  not a mirror of the producer.
- `faceIds` is the FULL FROZEN operative set — picked faces PLUS the tangent
  chain, expanded once at authoring by `PrepareOffsetFace`
  ([§7.6](#prepareoffsetface)) and persisted. The worker NEVER re-expands at
  regen (an upstream edit must not silently widen/narrow the operative set);
  `chainTangentFaces` is retained as authoring metadata for re-edit UX.
  **Kernel constraint (spike-characterized)**: `BRepOffset_MakeOffset`
  auto-propagates the offset across G1-tangent junctions, so a resolved
  operative set whose tangent closure (G1 at ≈1e-4 rad via
  `BRepLib::ContinuityOfFaces`) contains non-member faces ⇒ recoverable
  `OP_FAILED` naming the missing faces — the kernel cannot hold them fixed.
- `distance` is the USER's value, interpreted per `distanceType`; the per-face
  signed kernel offset `d` is derived EVERY regen from current upstream geometry:
  - `Offset`: `d = distance` (signed; positive = along the topological outward
    normal = grows material). Multi-face allowed; the ONLY type valid for a
    multi-face set that is not a coaxial cylindrical closure.
  - `Radius` / `Diameter` (cylindrical only): `σ = sign(n_out·r̂)` derived
    geometrically (boss +1, hole −1; requires `|n_out·r̂| ≈ 1`);
    `d = σ(distance − R)` for Radius, `d = σ(distance/2 − R)` for Diameter.
    Valid for ONE face or a coaxial equal-radius same-σ cylindrical set.
    Preflight `R + σd > semanticLengthTol` — the OCCT negative-radius
    inside-out result is never allowed.
  - `Total` (single planar face, chain OFF, `oppositeFaceId` present):
    thickness `t = n·(p_sel − p_opp)` against the PERSISTED opposite face
    (re-resolved verbatim each regen, never re-discovered); `d = distance − t`.
  - **The V3 blend path is `Offset`-ONLY.** `Radius`, `Diameter` and `Total` are
    ABSOLUTE — each is a statement about the operative SURFACE (a radius, a
    total thickness) — and with a blend in the closure the surface the user
    measured is not the surface that ends up moving. At `resultPolicyVersion:3`
    a non-`Offset` type over a blend-bearing closure is therefore refused
    `OFFSET_FACE_BLEND_WITH_ABSOLUTE_DISTANCE` rather than reinterpreted. The
    check runs at `classify`, BEFORE distance planning: plan first and the
    request dies on the generic "an absolute type operates on exactly one face"
    rule, and the record is never told the real reason.
- Construction tolerance and semantic operation resolution are separate. Every
  effective `|d|` must be at least `0.001 mm`; an identity or sub-resolution
  request is a recoverable `OP_FAILED` with no lifecycle event. Existing B-Rep
  tolerance may make an edit unbuildable, but may never turn it into unchanged
  geometry reported as success.
- Validity gate beyond `IsDone` + `BRepCheck`: exactly one solid, positive
  finite volume, no self-interference, AND semantic postconditions. Operated
  planes retain orientation and move by exactly `d`; operated cylinders remain
  coaxial at the predicted radius; every measurement/anchor sample is proven
  inside the trimmed face domain. Any miss or unprovable measurement ⇒
  recoverable `OP_FAILED`; the result is never published. Output B-Rep tolerance
  is capped at `max(0.001 mm, 2 × constructionTolerance)` and is never silently
  inflated. Values are NEVER clamped.
- Lineage: `modified` on `targetBodyId` (+ `rankKey`); element history folds via
  the offset image (`OffsetFacesFromShapes`/`OffsetEdgesFromShapes` — the public
  `Generated`/`Modified` lists are empty for faces, spike-characterized) through
  the partition; image gaps fall to the descriptor ladder.
- **V3 identity across the suppress → offset → reblend chain.** The three stages
  compose into ONE history, so the element map sees a single transition. The
  suppressed-then-recreated **blend face KEEPS its `ElementId`** and arrives as
  `elementMapDelta.relabeled`: that mapping has no kernel lineage and is
  ASSERTED, but only at the point where the reblend's reproduction proof has
  already passed on that exact pair. Dropping it would not mean "refuse to bind"
  — it would mean the descriptor+anchor ladder rebinds a cylinder of the same
  radius `d` away on generic evidence with no blend-specific proof at all. The
  blend's **two boundary edges are genuinely consumed** and land in
  `elementMapDelta.removed`; they are NOT synthesized onto a successor, because
  an edge the offset splits has no unique correspondence, so they fall to the
  confidence-gated ladder (§10) like any other lost element. A face-count change
  across the chain, or any input face without exactly one modified image, is
  `OFFSET_FACE_TOPOLOGY_CHANGED` / `OFFSET_FACE_REBLEND_NOT_REPRODUCED` — never a
  published result with a guessed map. Pinned by
  `protocol/fixtures/offset_face_v3_reblend.ndjson`, against its V2 twin
  `offset_face_v2_unchanged.ndjson`.

**OffsetFace refusal codes.** Every entry below is a `diagnostics[].code` on a
recoverable failure; the §8 top-level code stays `OP_FAILED`. Codes marked V3
are reachable only at `resultPolicyVersion:3`.

| code | refused because |
|---|---|
| `OFFSET_FACE_MALFORMED_FACE_IDS` | a present `faceIds`/`primaryFaceIds` is not an array of non-empty strings (refused, never filtered) |
| `OFFSET_FACE_REF_MISMATCH` | a present `inputs[]` has the wrong slot count, or a typed slot's `primary.elementId` does not equal its paired id |
| `UNSUPPORTED_OFFSET_FACE_RESULT_POLICY_VERSION` | `resultPolicyVersion` is present and outside `{2, 3}` (`stage: "preflight"`) |
| `OFFSET_FACE_CHANGE_TOO_SMALL` | the effective `|d|` is below the shape's authoring resolution — an identity edit is refused, never republished as success |
| `OFFSET_FACE_CLOSURE_MISMATCH` | **V3** the blend-aware closure of `primaryFaceIds` is not exactly `set(faceIds)` (evidence names `storedOnly` / `closureOnly`) |
| `OFFSET_FACE_BLEND_WITH_ABSOLUTE_DISTANCE` | **V3** `Radius`/`Diameter`/`Total` requested over a closure containing a blend |
| `OFFSET_FACE_DEPENDENT_NOT_A_BLEND` | **V3** a closure face that depends on the picks is not a recognizable blend |
| `OFFSET_FACE_BLEND_SURFACE_UNSUPPORTED` · `_BLEND_SUPPORT_UNSUPPORTED` | **V3** the candidate blend surface, or one of its supports, is outside the supported (cylinder / plane+cylinder) family |
| `OFFSET_FACE_BLEND_BOUNDARY_NOT_SIMPLE` · `_BLEND_EVIDENCE_INSUFFICIENT` | **V3** the blend/support boundary is not a single shared edge, or the sampled recognition evidence is too thin to certify |
| `OFFSET_FACE_MIXED_BLEND_RADII` · `_MIXED_BLEND_CONVEXITY` | **V3** the blend set to rebuild has more than one radius or mixed convexity — one rebuild pass cannot honour both |
| `OFFSET_FACE_UNSUPPORTED_VERTEX_BLEND` | **V3** a vertex blend (a corner patch joining three or more blends) is in the closure |
| `OFFSET_FACE_STAGE_*` | **V3** a stage's shape battery: `_STAGE_NULL_SHAPE`, `_STAGE_INVALID_SHAPE`, `_STAGE_NOT_SINGLE_SOLID`, `_STAGE_DEGENERATE_VOLUME`, `_STAGE_SELF_INTERFERENCE`, `_STAGE_KERNEL_REFUSED`, `_STAGE_SEMANTICS`. `stage` names WHICH of suppress / offset / reblend produced it |
| `OFFSET_FACE_OFFSET_*` | **V3** the offset stage's postconditions: `_OFFSET_ANCESTRY_NOT_UNIQUE`, `_OFFSET_SUPPORT_NOT_UNIQUE`, `_OFFSET_SEED_NOT_UNIQUE`, `_OFFSET_SEED_NOT_SHARED`, `_OFFSET_TOLERANCE_CAP` — the reblend seed edge or its supports could not be identified uniquely on the offset result, or the stage spent more than its tolerance budget |
| `OFFSET_FACE_SUPPRESSION_*` | **V3** the suppression stage's postcondition battery, each naming its own condition: `_SUPPRESSION_NOT_SINGLE_SOLID`, `_SUPPRESSION_INPUT_INVALID`, `_SUPPRESSION_NOT_DONE`, `_SUPPRESSION_FACE_COUNT`, `_SUPPRESSION_ANCESTRY_NOT_UNIQUE`, `_SUPPRESSION_BLEND_SURVIVED`, `_SUPPRESSION_SUPPORT_SURFACE_DRIFT`, `_SUPPRESSION_SEED_EDGE_NOT_FOUND`, `_SUPPRESSION_SEED_EDGE_AMBIGUOUS`, `_SUPPRESSION_VOLUME_DIRECTION`, `_SUPPRESSION_TOLERANCE_CAP` |
| `OFFSET_FACE_BLEND_*` (recognition) | **V3** the pre-suppression recognition battery: `_BLEND_NOT_RECOGNIZED`, `_BLEND_NOT_PROVED`, `_BLEND_CONVEXITY_UNKNOWN`, `_BLEND_BOUNDARY_NOT_LINEAR`, `_BLEND_BOUNDARY_LENGTH_MISMATCH` |
| `OFFSET_FACE_REBLEND_*` | **V3** the rebuild's reproduction proof: `_REBLEND_FAILED`, `_REBLEND_INPUT_INVALID`, `_REBLEND_NOT_GENERATED`, `_REBLEND_FACE_NOT_UNIQUE`, `_REBLEND_NOT_CYLINDER`, `_REBLEND_RADIUS`, `_REBLEND_NOT_RECOGNIZED`, `_REBLEND_SUPPORTS_MISMATCH`, `_REBLEND_NOT_PROVED`, `_REBLEND_CONVEXITY`, `_REBLEND_BOUNDARY_NOT_SIMPLE`, `_REBLEND_BOUNDARY_LENGTH`, `_REBLEND_EVIDENCE`, `_REBLEND_TOLERANCE_CAP` |
| `OFFSET_FACE_REBLEND_NOT_REPRODUCED` · `OFFSET_FACE_TOPOLOGY_CHANGED` | **V3** the identity gate: the composed history does not carry every input face to exactly one distinct image, or the chain changed the face count |

These are diagnostic codes only; the §8 top-level code stays `OP_FAILED`. The
preview lane reports the same code as the commit for the same candidate.

ONE EXCEPTION, deliberately: a suppression refusal that is really a
PUBLICATION-tier decision (`SUPPRESSION_NOT_PUBLISHABLE`) is NOT re-prefixed into
this vocabulary. It is unfolded back into the form every other publication
refusal in the worker uses — top-level `GEOMETRY_INVALID` plus
`diagnostics[].reasonCode` per [§7.2](#72-regen--executeplan) — so a reader routes
on it with the machinery it already has, instead of meeting the same refusal
twice under two taxonomies.

**LinearPattern** (`op.linearPattern`) — `count` copies of a source body translated
`spacing` along `direction`. Field names from OneCAD-CPP `LinearPatternParams`
(the C++ flat `dirX/Y/Z` is a single `direction: [x,y,z]`). Added M6a.

```json
// inputs: [ semanticRef(source body) ]
// params
{ "sourceBodyId": "body_1", "direction": [1,0,0], "spacing": 40.0, "count": 3,
  "fuseResult": false, "resultPolicyVersion": 2 }
```

- `count` is an integer `[2,128]`; `|spacing| ≥ 1e-9`; `direction` non-zero
  (normalized). Instance `i ∈ [1, count)` is translated `direction·spacing·i`.
- **Absent `resultPolicyVersion` is the raw-worker V1 interpretation:**
  `fuseResult:true` fuses source + instances into legacy aggregate body
  `body_<opId>`; `false` gathers the same into one compound body; source remains
  unchanged. On every writable `.onecad` open, core migrates such records to V2,
  clears the stale aggregate outputs/body/element cache, and seeds persisted
  NeedsRepair on every downstream record that named the retired aggregate. No V2
  child is selected automatically. A direct raw worker plan that bypasses document
  loading still reads absence as V1 for protocol compatibility.
- **`resultPolicyVersion:2`:** source is instance zero. With `fuseResult:false`, it
  emits exactly `count−1` created children `body_<opId>:<k>`, where child `k` is
  transformed instance `k+1`; source emits no lifecycle event and stays unchanged.
  With `fuseResult:true`, the connected fused result modifies `sourceBodyId` in place;
  a disconnected result refuses `PATTERN_DISJOINT_RESULT`. New child bodies inherit
  source body visibility/color, but not source face identities or face colors. New
  authoring emits only integer `2`. Other numeric versions load and re-save verbatim,
  but execution refuses recoverably with `UNSUPPORTED_PATTERN_RESULT_POLICY_VERSION`.
  Re-edit preserves stored `fuseResult`; writable-open migration means legacy absence
  does not reach a normal re-edit. Count reduction removes only tail children;
  retained child IDs remain stable, and suppression removes children without
  modifying source.

**CircularPattern** (`op.circularPattern`) — `count` copies rotated about an axis.
Field names from OneCAD-CPP `CircularPatternParams` (flat `axisX/Y/Z` +
`axisDirX/Y/Z` → `axisOrigin` + `axisDirection`). Added M6a.

```json
// inputs: [ semanticRef(source body) ]
// params
{ "sourceBodyId": "body_1", "axisOrigin": [0,0,0], "axisDirection": [0,0,1],
  "angleDeg": 360.0, "count": 3, "fuseResult": false, "resultPolicyVersion": 2 }
```

- `count` is an integer `[2,128]`; `axisDirection` non-zero. The per-instance step angle is
  `angleDeg / count` (OneCAD-CPP parity — divides by `count`, **not** `count−1`);
  instance `i ∈ [1, count)` is rotated `step·i` about `(axisOrigin, axisDirection)`.
- `fuseResult`, `resultPolicyVersion`, child ordinal mapping, and lineage are identical
  to LinearPattern.

**FeaturePattern** (`op.featurePattern`, semantics version 1) — replay an explicit
timeline-ordered feature chain for each non-seed instance. The persisted record
contains only `sourceRecordIds`, `layout`, `count`, and `semanticsVersion`; Rust
adds derived `sourceOps` to the effective wire record by lowering every source
through the ordinary operation converter.

```json
{
  "sourceRecordIds": ["<hole-record>", "<chamfer-record>"],
  "layout": { "kind": "Circular", "axisOrigin": [0,0,0],
              "axisDirection": [0,0,1], "angleDeg": 360.0 },
  "count": 4, "semanticsVersion": 1,
  "sourceOps": [
    { "sourceRecordId": "<hole-record>", "opType": "Hole",
      "params": {}, "inputs": [], "determinism": {} }
  ]
}
```

- `count` is an integer in `[2,128]` and includes the already-retained source
  instance. `semanticsVersion` is the integer `1`; fractional numeric values are
  malformed, never truncated.
  Linear spacing is finite, signed, and non-zero and uses a normalized non-zero
  direction. Circular angle is finite, signed, non-zero, and at most 360 degrees
  in magnitude; it uses
  `angleDeg/count`, matching CircularPattern.
- **Bounds (ONECAD-538, 2026-12-16).** No instance may be displaced more than
  `1e9` mm: the translation part of every instance transform (`spacing·i` along
  the direction for Linear; the world origin's displacement under the rotation
  about `axisOrigin` for Circular) must have a finite length `≤ 1e9`. Past it the
  `|coordinate| × 1e-14` conditioning term exceeds authoring resolution / 100,
  and far enough out binary64 collapses profile endpoints (a Linear spacing of
  1.5e308 crashed the worker inside OCCT). The worker checks every instance
  BEFORE any executes and refuses by name as a preflight `OP_FAILED` with
  `detail.diagnostics[0].reasonCode` `FEATURE_PATTERN_EXTENT_OUT_OF_RANGE`
  (`stage` `"preflight"`) and `evidence: { "param": "layout", "instance",
  "value", "max" }`, where `value` is the displacement length, or `null` when it
  is not finite (documented here in §7.3 prose, the `GEAR_PARAM_OUT_OF_RANGE`
  precedent). Nothing executes, so the predecessor geometry is untouched.
- Sources are explicit, unique, earlier, applied records in timeline order. A
  source FeaturePattern, unsupported adapter, disconnected chain, multiple host
  lineages, skipped copy, or per-instance override is refused before execution.
- Each non-seed instance replays its source operations through the same candidate
  executor as a top-level step. Nested results stay worker-local. Success emits
  only the canonical created child or final modified host lifecycle; any nested
  failure restores the complete outer candidate (bodies, element partition,
  sketch materialization and last-sketch state).
- Instance operation/element IDs are UUID-shaped SHA-256 derivations over
  `onecad.feature-pattern.v1\0pattern\0source\0instance`, with RFC 4122 version-5
  and variant bits. A collision refuses the pattern.
- A successfully resolved body-subelement reference is journaled immediately
  before its source operation executes, keyed by source record, effective
  `{opType,params,inputs,determinism}` hash, input index, body, element and kind.
  This transient evidence follows accepted heads and in-memory checkpoints; it is
  rebuilt by full replay after restart. Missing, incomplete, ownership-mismatched,
  or hash-mismatched evidence is `NeedsRepair` and never falls back to frozen intent.
- The worker also keeps a transient factual topology-owner ledger. Supported
  operation adapters classify exact live OCCT history as inherited survivors or
  successors, operation-created births, conflicts, or unknown outputs. The ledger
  records producer record IDs, not pattern-relative roles. FeaturePattern derives
  producer-local versus retained-host support from that evidence and its selected
  source IDs; unknown or conflicting ownership never means host support. The ledger
  is checkpointed and rolled back with candidate geometry and rebuilt by replay.
- A downstream source reference is rewritten to the instance's virtual ElementId
  and resolved against the preceding instance output using that current evidence. Descriptor/anchor ambiguity
  is `NeedsRepair` before ordinary whole-body resolution runs; zero or multiple
  producer-output matches never fall through to select a congruent source twin. A host
  face may retain its source identity only when it is the same operative face.
- Worker semantics version 1 currently executes these fail-closed chain shapes:
  `Hole → Chamfer...` on one host; `Sketch → Blind Extrude(NewBody) →
  (Fillet|Chamfer)...`; one or two directly consumed sketches followed by
  `Revolve(NewBody, sketchLine axis) → (Fillet|Chamfer)...`; and exactly
  `Sketch → Blind Extrude(Add|Cut, targetBodyId) → (Hole|Fillet|Chamfer)...` on one
  shared host. These chains accept only supported straight-edge modifiers;
  independent chains publish each child as `body_<pattern-opId>:<instance-1>`.
  Shared-host Add/Cut retains the designated host identity and rejects an instance whose
  face/edge/vertex identity set is unchanged. Both Linear and Circular layouts
  replay transformed sketch planes. Other modes, references, curve classes, and
  chain shapes remain unsupported until their producer evidence is specified and
  cross-track tested.

**MirrorBody** (`op.mirrorBody`) — reflect a source body across a plane. Field names
from OneCAD-CPP `MirrorBodyParams` (flat `planePointX/Y/Z` + `planeNormalX/Y/Z` →
`planePoint` + `planeNormal`). Added M6a.

```json
// inputs: [ semanticRef(source body) ]
// params
{ "sourceBodyId": "body_1", "planePoint": [0,0,0], "planeNormal": [1,0,0], "fuseWithOriginal": false }
```

- The mirror plane passes through `planePoint` perpendicular to `planeNormal`
  (`gp_Trsf::SetMirror(gp_Ax2(planePoint, planeNormal))`).
- `fuseWithOriginal` (default `false`): `true` ⇒ source + mirror image FUSED into
  one solid; `false` ⇒ the mirror image alone. Either way ONE new body
- A `fuseWithOriginal:true` mirror whose image never touches its source fuses into
  a compound of two solids: a recoverable `OP_FAILED` carrying diagnostic
  `MIRROR_DISJOINT_RESULT` (`stage:"publication"`, plus the publication
  `reasonCode` `PUBLICATION_TOO_MANY_SOLIDS` and its shape evidence), the same
  "move the plane" refusal Pattern names `PATTERN_DISJOINT_RESULT` — not a generic
  `GEOMETRY_INVALID`. Kernel-hardening WP-C, 2026-09-02; pinned by
  `protocol/fixtures/publication_refusal.ndjson`.

**ImportStep** (`op.importStep`) — materialize the solids of a STEP file as
document bodies, as a **plan step** (NOT a session verb: an import must live on
the timeline so full-replay regen reproduces it, be fenced like every op, and
advance `historyPrefixHash`). Added 2026-08-02 (WP-A).

```json
// inputs: [] — an import depends on nothing
// params (hashed — no bytes, no paths)
{ "sourceSha256": "ab12…64 hex chars…", "sourceCodec": "step",
  "sourceName": "bracket.step", "healPolicy": "v1", "unitScale": 1.0,
  "brepFormat": null, "provenanceSha256": null }
// wire-only, NON-hashed, injected by Rust at lowering time (§7.8 temp-path rule):
{ "path": "/tmp/onecad/import_ab12.step" }
```

- `sourceSha256` — content address of the authoritative source bytes, stored in
  the document container's `imports/` section; Rust materializes them to a temp
  `path` for the worker. The hash covers the params, so a re-import (new file
  version) is an ordinary `updateOperationParams` that dirties the step.
- `sourceCodec` ∈ `"step"` | `"brep"` — which byte form the worker replays.
  `step` runs the full pinned reader pipeline below; `brep` deserializes
  BinTools bytes previously produced by that pipeline (`brepFormat` pins the
  BinTools format version; REQUIRED iff codec is `brep`).
- `provenanceSha256` (optional, skip-none) — when `sourceCodec` is a CONVERTED
  replay form (brep-primary policy), the sha of the user's ORIGINAL bytes,
  co-stored in `imports/` for re-export / future re-heal. Referenced here so the
  save-time refcount pins the provenance blob; absent when the replayed blob IS
  the original. MUST differ from `sourceSha256`.
- `healPolicy` (`"v1"`) versions the fixed, unconditional pipeline: pinned
  `Interface_Static` knobs (`xstep.cascade.unit=MM`, `read.precision.mode=0`,
  `read.step.product.mode=1`; all knobs saved + restored around the read) →
  `STEPControl_Reader` → `TransferRoots` → sew → `ShapeFix_Shape` → solid
  promotion → deterministic solid ordering. The transform is a pure function of
  the source bytes, so replay is stable; a future `v2` never silently re-heals
  existing documents.
- `unitScale` (default `1.0`) — explicit post-transfer uniform scale escape
  hatch for files with missing/ambiguous `length_unit` (the reader itself always
  converts to mm; a conversion is reported as a `STEP_UNIT_CONVERTED`
  diagnostic).
- **Body minting**: N resulting solids mint ordered `created` children under the
  §2/§7.2 rules — `body_<opId>:<k>` for N > 1, plain `body_<opId>` for exactly
  one — with **no** `deleted` parent (creation ex nihilo). Bodies SHOULD be
  named from STEP product names where recoverable (delivered via the step's
  diagnostics/metadata, not the id).
- **Post-heal quarantine is fail-closed.** Every final solid is re-checked after
  unit scaling. A failed `BRepCheck_Analyzer`, or an analyzer exception (UNKNOWN),
  still publishes the shape for view/export but marks its `created` event
  `health:"quarantined"` and emits `IMPORT_QUARANTINED`. Quarantined bodies are
  persisted as such and cannot be targets/tools/supports of normal modeling
  operations; no validator exception is interpreted as healthy geometry.
- **Failure is recoverable**: a malformed/unreadable file is `OP_FAILED` on the
  step (publish ≤ m−1, Invariant 6), NEVER `PROTOCOL_ERROR` — a user data
  problem must not tear down the worker. Diagnostics vocabulary: `STEP_SEWN`,
  `STEP_HEALED`, `STEP_UNIT_CONVERTED`, `STEP_NO_SOLIDS`, `STEP_ROOT_SKIPPED`,
  `STEP_INVALID_SHAPE`, `STEP_DUPLICATE_SOLIDS`, `STEP_GEOMETRY_OMITTED`.
- **Import is solids-only; surface loss is named** (kernel audit 2026-11-11). A
  transferred root that yields solids AND open shells or faces outside any shell
  imports only the solids (surfaces are never promoted to bodies) and carries
  `STEP_GEOMETRY_OMITTED` whose message names the root and the omitted open-shell
  and free-face counts. A root that yields no solid at all stays
  `STEP_ROOT_SKIPPED`.

**TransformBody** (`op.transformBody`) — rigid placement of one or more bodies:
translate + rotate about a frozen pivot, optionally as copies. The light
multi-part "position parts for fit-check" primitive — parametric, ONE cumulative
record per placement intent, re-edited in place (never a stack of nudges).
Added 2026-08-02 (WP-B W0).

```json
// inputs: [ semanticRef(target body) × N ] — mirrors params.targets
// params
{ "targets": ["body_1", "body_2"],
  "translate": [10.0, 0.0, 5.0],
  "rotate": { "center": [0,0,0], "axis": [0,0,1], "angleDeg": 90.0 },
  "copy": false }
```

- **Evaluation order is normative**: `X' = T ∘ R(center, axis, angleDeg) · X`
  (rotate about the pivot first, then translate). Each `translate` component and
  `angleDeg` is a scalar (expression-capable); `center`/`axis` are plain Vec3.
- `center` is **frozen at first authoring** (the targets' combined bbox centre
  at that moment) and never re-derived — re-edits recompose against the stored
  pivot, so repeated edits are exact (no drift) and the stored form stays
  canonical.
- Validation: `axis` non-zero when `angleDeg ≠ 0`; all components finite;
  `targets` non-empty, no duplicates; a zero motion (identity) is legal and a
  geometric no-op.
- **Lineage**: `copy: false` ⇒ every target emits `modified` — the FIRST
  body-level op with modify lineage; the worker keeps its
  `BRepBuilderAPI_Transform` history alive so the element-map partition rebinds
  every tracked element at level 1 (no descriptor scoring), and additionally
  applies the same rigid motion to each entry's stored `anchor` world point
  (`apply_placement` — anchors are physical points that move WITH the body).
  `copy: true` ⇒ sources preserved (no event) and the copies mint under the §2
  N-body rule: one target ⇒ plain `body_<opId>`, N > 1 ⇒ `body_<opId>:<k>` with
  `k` = the target's index in `targets`.
- **§9/§10 edit-safety gate (V1, normative until anchor pick-frame
  compensation ships)**: level-1 partition rebinds stay EXACT under a rigid
  transform, so ops authored after a transform resolve honestly. Descriptor
  SCORING, however, compares frozen record evidence against moved geometry — a
  congruent-feature decoy at the anchor's new location can outscore the true
  element (a silent wrong bind, the H5-B class). Therefore **editing the params
  of, suppressing, or un-suppressing a `TransformBody` seeds `NeedsRepair` on
  every downstream ref whose producing body is in the transform's target
  lineage** — those refs re-resolve only through the repair flow, never by
  silent scoring. The seeding rides the same undo entry as the edit, so undo
  restores the previous binding state exactly. Deterministic-loud beats
  silent-wrong.
  `body_<opId>` (NewBody lineage; source preserved). Empty `elementMapDelta`.

**PlaceComponent** (`op.placeComponent`) — instantiate a Component Library
entity as a first-class placed instance (spec §3.1). New v2 op, no
OneCAD-CPP analogue. Added 2026-08-12 (Component Library WP-0.2/WP-1.2).

```json
// inputs: []  — ALWAYS empty, even when `mate` is set (P3 WP-3.1; see the
//          `mate` bullet below and the 2026-08-13 §14 entry for why)
// params
{ "componentId": "onecad.std.iso4762",
  "componentVersion": "1.0.0",
  "componentRevision": "sha256:9f2c…",
  "params": { "thread": "M6" },
  "source": { "kind": "generator", "generatorId": "iso4762", "generatorVersion": 1 },
  "mate": { "selfAttachment": "shank_axis",
            "target": { "primary": {"bodyId":"body_1","elementId":"el_…","kind":"face"},
                        "anchor": {"worldPoint":[10,5,0]} },
            "kind": "concentric", "flipped": false,
            "targetAxis": [0, 0, 1], "targetSidedness": "hole",          // optional (WP-I)
            "selfFrame": { "origin":[0,0,10], "z":[0,0,1], "x":[1,0,0] } },   // optional
  "placement": { "translate": [10.0, 5.0, 0.0],
                 "rotate": { "center": [0,0,0], "axis": [0,0,1], "angleDeg": 0.0 } } }
```

- **Lineage: mints a NewBody** (`body_<opId>`), `modified` on nothing — a
  placed component is a first-class instance, never a copied-in body (spec
  §3). A component resolves to exactly ONE solid in v1 (spec §9,
  `single_solid_policy`).
- `source.kind` ∈ `generator` | `embedded` | `document` | `profile` — **all
  four implemented** (WP-3.2, WP-C). An unknown kind refuses recoverably with
  `UNSUPPORTED`.
  - `generator` — `{generatorId, generatorVersion, params}`. Table-driven per
    thread size (spec §6) and DISPATCHED PER FAMILY on `generatorId`. The
    registered set is **`iso4032`, `iso4762`, `iso7089`**, each at version 1:
    - `iso4762` — socket head cap screw; params `thread` (M2..M12, default
      `M6`), `length` (mm, default 20), `thread_detail` (`cosmetic` default |
      `simplified` | `modeled`). Head z ∈ [0, k], shank z ∈ [−length, 0].
    - `iso4032` — hex nut (style 1); param `thread` (M2..M12, default `M6`).
      Hexagonal prism across-flats `s`, height `m`, through bore at the nominal
      `d` (cosmetic thread; the 30° corner chamfer is not modeled). `length` and
      `thread_detail` are accepted and ignored.
    - `iso7089` — plain washer, normal series; param `thread` (M2..M12, default
      `M6`; the bore is the washer's `d1`, e.g. 6.4 mm for M6, 10.5 mm for M10).
      `length` and `thread_detail` are accepted and ignored.

    A nut or washer seats its bearing face at the local origin (z = 0) and
    occupies z ∈ [0, thickness] — it sits ON the surface it is mated to (a plane
    mate aligns local +Z with the target face's outward normal).
    Dimensions are the worker's `FastenerTables.cpp` rows (BOLTS, see
    `THIRD_PARTY_NOTICES`). The other families
    (`iso15` · `iso4014` · `iso4017` · `iso7093` · `iso7380` · `nema17` ·
    `nema23`) were removed with the library seed catalog's `SEED_VERSION` 4 and
    are not registered. Re-adding a family requires a generator, a table, a seed
    entry and a fixture. An unregistered `generatorId` fails recoverably with
    `OP_FAILED`, naming the registered ids — it does **not** fall back to any
    family (the silent substitution spec §0 invariant 4 forbids). Fixtures:
    `place_component_iso4032.ndjson`, `place_component_iso7089.ndjson`.
    - **`generatorVersion` is enforced.** Each registered family builds exactly
      one version (`iso4032`, `iso4762`, `iso7089` → `1`). A record whose `generatorVersion` is absent,
      non-integer, or different is refused recoverably with `UNSUPPORTED`
      BEFORE any geometry is built; the message names the generator id, the
      requested version (`<absent>` when missing) and the supported version.
      Rust always serialises a `u32`, so the absent leg is the worker's own
      defence for a hand-edited or foreign document. An unregistered id is not
      version-checked (it takes the `OP_FAILED` refusal above). Fixture:
      `place_component_generator_version_refusal.ndjson`.
    - `params.thread` / `.length` / `.thread_detail` are the fastener free
      params; an unknown `thread` fails loudly with the known values, and an
      ABSENT one takes the documented default (`M6`, 20 mm, `cosmetic`). Every
      string under `params` reaches the generator verbatim, so a new key is not a
      wire change.
  - `embedded` / `document` — a BAKED solid, carried as a content-addressed
    blob in the placing document's own `imports/` section:
    `{sha256, codec, brepFormat}`, plus `documentSha256` (the frozen authoring
    document, provenance only) on `document`. The bytes reach the worker as a
    **wire-only, NON-hashed `source.path`** Rust injects from its materialized
    blob — the same mechanism, and the same "an unmaterialized blob lowers an
    EMPTY path so only THAT step fails" rule, as `ImportStep` (§7.3). `codec` /
    `brepFormat` carry the identical meaning and the identical
    version-pin refusal.
    A `document` source may also carry `params` — the free-parameter values its
    blob was RE-BAKED at (WP-F1.3, spec §3.2). They are provenance and UI state,
    never a regen input: the geometry they produced is already in `sha256`, the
    re-bake happens Rust-side on its own worker, and this worker ignores them
    exactly as it always has.
  - `profile` — a **length-parametric extrusion of an embedded planar profile**
    (Component Library WP-C). It exists because vendor stock arrives as one
    fixed length — an aluminium extrusion STEP is a 500 mm stick — while the
    component must be placeable at any length. `{sha256, codec, brepFormat,
    params}`, plus the same wire-only, NON-hashed `source.path` Rust injects for
    the other blob kinds, and the same "an unmaterialized blob lowers an EMPTY
    path so only THAT step fails" rule.
    - `codec` MUST be `"brep"` and `brepFormat` MUST pin the BinTools version
      this worker writes. Any other codec is `PROFILE_CODEC_UNSUPPORTED`: the
      `step` and `xbf` readers on this lane return SOLIDS, so accepting them
      would answer a face question with a solid reader and fail obscurely. A
      `brepFormat` that is absent, non-integer, or a version this worker does not
      write is `PROFILE_FORMAT_UNSUPPORTED` — the same loud-not-misparsed rule
      `ImportStep` enforces, given a name here because §7.3 promises every
      FACE-shaped refusal on this kind carries one.
    - The blob is exactly ONE planar `TopoDS_Face` — one outer wire plus zero or
      more inner wires — either bare or wrapped in a single-child compound (the
      same "a producer that skipped the compound wrapper still replays" leniency
      the solid reader grants). Anything else is `PROFILE_BLOB_NOT_ONE_FACE`; a
      non-planar face is `PROFILE_FACE_NOT_PLANAR`.
    - **The worker enforces exactly three canonicality properties**: the face's
      surface is a plane through `z = 0` (|d| ≤ 1e-6 mm), its
      orientation-corrected unit normal is `+Z` (|n − (0,0,1)| ≤ 1e-6), and its
      AREA centroid is on the local origin (|c| ≤ 1e-6 mm,
      `BRepGProp::SurfaceProperties`, holes subtracted). Violation is
      `PROFILE_FACE_NOT_CANONICAL`. The first two decide which way the prism
      grows; the third decides WHERE the component lands — an off-centre face is
      still on `z = 0` with a `+Z` normal, so without this check the instance
      sits that far from its `placement.translate` and nothing anywhere refuses,
      which is the silent-wrong-position class this design exists to stop. All
      three are one cheap measurement each.
      The REMAINING half of the ingest convention — the tie-broken principal
      in-plane axis on `+X` — is an AUTHORING rule owned by the component-library
      spec and is deliberately NOT re-checked here: that one alone would need a
      per-regen eigen-solve whose degenerate branch is platform-sensitive, and a
      component must never start refusing because a last bit moved. A
      rotated-but-centred profile still places in the right PLACE; an off-centre
      one does not, which is why the line is drawn here and not earlier.
    - `params.length` is millimetres, REQUIRED, finite, and `0 < length ≤ 1e5`;
      otherwise `PROFILE_LENGTH_INVALID`. Unlike a `document` source's `params`
      (provenance only, never read here), this one IS a regen input — it is the
      entire point of the kind. It is covered by the planner hash, so editing it
      moves geometry rather than relabelling it, and it needs no re-bake.
    - The solid is `BRepPrimAPI_MakePrism(face, gp_Vec(0, 0, length))`, followed
      by the SAME Tier-A input preflight, `placement` transform and single-solid
      publication every other kind runs. Spec §9's one-solid rule holds by
      construction: a prism over one face is one solid.
    - Every refusal above is a recoverable `OP_FAILED` whose fine-grained reason
      rides `detail.diagnostics[].reasonCode` (§8) — one of
      `PROFILE_CODEC_UNSUPPORTED` | `PROFILE_FORMAT_UNSUPPORTED` |
      `PROFILE_BLOB_NOT_ONE_FACE` | `PROFILE_FACE_NOT_PLANAR` |
      `PROFILE_FACE_NOT_CANONICAL` | `PROFILE_LENGTH_INVALID`. The top-level
      `error.code` taxonomy is closed and does not grow.
      The two BLOB-PLUMBING legs are deliberately excluded and carry the generic
      `OP_FAILED` of `embedded`/`document` with no reason code: an unmaterialized
      blob (empty `source.path`) and a path that is not a readable file. Those
      failures are identical for every blob-backed kind and say nothing about the
      face, so giving them a `PROFILE_*` name would claim a diagnosis this kind
      did not make.
    - `DetachComponent` inherits this kind unchanged (it carries the identical
      `source` shape): a detached profile component keeps re-extruding from its
      frozen `params.length`, which is indistinguishable from a static copy —
      the same property a `generator` source has.
    - The canonical face itself is produced by [`ExtractPrismProfile`](#extractprismprofile)
      (§7.8), which is the only thing in the protocol that can emit one.
  - The two BAKED blob kinds (`embedded` / `document`) are read by the SAME
    reader and differ only in the record's provenance fields; both must resolve
    to **exactly one solid** (spec §9), and a blob carrying more is refused
    rather than reduced. `profile` is the third blob-backed kind: it shares the
    blob PLUMBING — copy-in, refcount, `source.path` injection, the sha256 and
    format pin — but not the reader, because its blob is a FACE and it therefore
    owns the refusal vocabulary above.
- `mate` is optional; absent ⇒ dropped in free space, positioned by
  `placement` alone. When present, `target` is a full semantic ref so the
  resolution ladder can re-resolve it after upstream edits — this is what
  makes the mate PERSISTENT (spec §5.5). **Re-seated by the worker on every
  regen since P3 WP-3.1**: the target is re-resolved mid-`ExecutePlan` (so it
  sees same-tick geometry), the seat recomputed from the mate kind + resolved
  frame + flip, and the new transform echoed back on `planStep.matePlacement`
  (§7.2) for Rust to persist. Unresolvable ⇒ a `NeedsRepair` item and the
  frozen `placement` stands — the component ALWAYS publishes, never drops,
  never silently moves. `mate.target` deliberately does NOT ride in `inputs[]`:
  the generic `resolve_input_refs` pre-flight treats an unresolved input as
  blocking, which would publish ZERO bodies for a component whose target was
  deleted — the opposite of the rule above.
  - **Coincident seat (kernel-hardening WP-I, 2026-09-04).** The seat is the
    attachment point's current world position PROJECTED onto the resolved plane
    along its normal (`frame.origin` is therefore REQUIRED on a coincident frame;
    a frame without it is malformed ⇒ the unresolvable path above, never a
    guess). `flipped` still picks the side. So a target plane that moves along
    its own normal — a plate that gets thicker — moves the component with it.
    *Measured red-first 2026-09-04 (`worker/tests/test_component_mate_reseat.cpp`,
    `src-tauri/tests/component_ops.rs`):* the seat used to be the attachment
    point VERBATIM, so a 5 → 8 mm plate left its coincident-mated screw 3 mm in
    the air with no diagnostic (finding component-gear-0).
  - **Seat on the face (coincident kind only).** After a COINCIDENT seat is
    solved it is classified against the resolved planar face with
    `BRepClass_FaceClassifier` at the face's own tolerance
    (`BRep_Tool::Tolerance(face)`); `ON` and `IN` seat, `OUT` (the target shrank
    past the seat) halts with the §9 op-built item `mateSeatOffFace` — the
    component publishes at its frozen `placement`, as for every other mate halt.
    A concentric seat lies ON THE AXIS, one radius away from the cylindrical
    face, so no face classification applies to it; whether its axial position
    still lies within the face's extent is a recorded follow-up (it needs a
    frozen axial datum the record does not carry).
  - **`mate.targetAxis` / `mate.targetSidedness` (OPTIONAL, concentric kinds).**
    `targetAxis` is the target's §7.5 `frame.axis` (unit, world) FROZEN into the
    record; `targetSidedness` is the §7.5 `sidedness` frozen beside it. The
    client sends NEITHER at placement (the placement gesture carries no axis):
    both are written ONCE by the §7.2 `mateResolved` adoption on the first regen
    that resolves the mate — which for a freshly authored mate is the regen the
    placement commit itself triggers, against the same head the pick classified.
    Absent on planar targets and on every record written before this build
    (hash-neutral when absent, the `selfFrame` precedent); a pre-WP-I record is
    backfilled by the same adoption on its first regen under this build. On re-seat the worker computes
    `d = resolvedAxis · targetAxis`: `d ≥ −0.5` ⇒ seat exactly as before
    (`direction = flipped ? −axis : axis`; the parametric axis follows a rigid
    motion of the target, which is the mate's promise); `d < −0.5` — the
    anti-parallel band, the only signature a REBUILD-REVERSED surface leaves — ⇒
    the component publishes at its frozen `placement` and the step carries the §9
    op-built item `mateAxisReversed`. A `targetSidedness` that no longer matches
    the resolved `sidedness` raises the same item (a hole that became a pin is a
    different feature). `flipped` stays the ONLY orientation bit: the repair
    rewrites it and re-freezes `targetAxis`; there is no second persisted sign.
    *Why halt, not re-sign:* a cylindrical face has no intrinsic axial sign — the
    parametric axis of the same physical hole reverses when the feature that
    builds it is re-authored from the other side, and nothing on the face can
    tell that apart from a 180° rigid turn of the target. The frozen world axis is
    the same principle as the §9 `anchor.worldPoint`: evidence, not a rule.
    *Recorded limit:* detection is guaranteed only while the target has not been
    rigidly re-oriented by more than 60° since `targetAxis` was frozen or repaired;
    a target mirrored IN PLACE reverses both discriminators and halts (a handedness
    change deserves a confirmation). *Measured red-first 2026-09-04:* the same
    hole rebuilt with `gp_Ax2(origin, −Z)`, identical volume, identical element id,
    spun the mated component 180° with zero repair items (finding component-gear-5).
- **Generator bounds (kernel-hardening WP-I, 2026-09-04).** For a `generator`
  source whose family reads a `length` param — today only `iso4762`
  (`known_generator_ids()`; the NEMA families read none) — `length` MUST be a
  finite value in `(0, 1000]` mm, and when `detail` is `simplified` or `modeled`
  (the two that cut thread rings; `cosmetic` cuts none) the ring count
  `floor(length / pitch)` MUST be ≤ 500, `pitch` being the family table's value
  for the size (not a wire param). Rust refuses the length bound at authoring
  when the param is present (the generator param map is untyped, so the worker
  is the backstop); the worker refuses both by name as a preflight `OP_FAILED`
  with `detail.diagnostics[0].reasonCode` `GENERATOR_PARAM_OUT_OF_RANGE` and
  `evidence: { "param": "length" | "turns", "value", "min", "max" }`, before any
  geometry is built. The ring construction polls the cancel token once per ring
  (a new cancellation point: the generator lane can now answer `CANCELLED`
  during construction); the single boolean that cuts the rings remains
  uninterruptible. *Measured red-first 2026-09-04
  (`worker/tests/test_component_generators.cpp`):* a 1 000 000 mm M6 screw
  built in 1.3 ms; a 1000 mm M2 with pitch 0.4 would cut 2500 rings.
- `mate.selfFrame` is **optional** (Component Library WP-F1.1, spec §2.1/§5) —
  the component-LOCAL basis `selfAttachment` seats from, frozen into the record
  at authoring out of the package's `[attachments].<key>.frame`. Three plain
  Vec3s: `origin` is the local point that lands on the target's seat point, `z`
  the local direction aligned to the target axis / outward normal, `x` the roll
  reference about `z`. Right-handed — `y` is DERIVED (`z × x`) and never sent,
  so a left-handed basis cannot be expressed. Both axes are already orthonormal
  when they reach the worker (Rust normalizes and re-orthogonalizes at manifest
  parse); a record carrying otherwise is re-orthogonalized rather than trusted.
  - The seat solve composes it as **`M = S ∘ F⁻¹`**: `S` is the seat transform
    from (`kind`, resolved frame, `flipped`), `F` maps component-local identity
    onto the attachment frame. So the ATTACHMENT POINT lands on the target,
    not the component's model origin.
  - The regen re-seat's stand-in for the cursor becomes **the attachment
    point's current world position** (`placement` applied to `selfFrame.origin`)
    rather than the raw `placement.translate`. Anchoring on the body origin
    would re-subtract the frame offset on every regen and walk the component
    along the axis a frame-length per tick; anchoring on the attachment makes
    an unchanged re-seat an exact fixed point. Identical for an absent frame,
    where the two are the same point.
  - **ABSENT ⇒ the identity frame**, and the worker takes an early return
    through the pre-WP-F1.1 arithmetic — every document written before this
    lands re-seats byte-identically. It is frozen, never re-read from the
    library on regen, for the same reason `source` is: spec §4 requires a
    placement to re-seat with the library deleted, and a package revision that
    moves its attachment must not silently move already-placed instances (that
    is an explicit `replaceComponent`, which re-freezes).
- `placement` — SAME normative order as TransformBody: `X' = T ∘ R(center,
  axis, angleDeg) · X`. `rotate` defaults to the identity rotation when
  absent.
- `componentRevision` is the package content hash at PLACE TIME (spec §4). The
  worker and regen NEVER consult the library or compare it: the cached
  `source`/`placement` this op already carries stay authoritative for geometry,
  so a deleted library or a drifted revision changes no regen result. Revision
  drift and missing definitions are reported by the app layer as per-instance
  status (`Linked` / `UpgradeAvailable` / `DefinitionMissing` /
  `RevisionMismatch`) without emitting `NeedsRepair` and without altering the
  plan outcome.

**DetachComponent** (`op.detachComponent`) — drop a placed component's
library identity, keeping its cached geometry as an ordinary body: "the
honest break link" (spec §3.4). New v2 op, no OneCAD-CPP analogue. Added
2026-08-12 (Component Library WP-1.2).

```json
// inputs: []  — no mate, no identity, no topological dependency at all
// params
{ "source": { "kind": "generator", "generatorId": "iso4762", "generatorVersion": 1 },
  "placement": { "translate": [10.0, 5.0, 0.0] } }
```

- **Same `source`/`placement` shape as `PlaceComponent`, minus
  `componentId`/`componentVersion`/`componentRevision`/`mate`** — spec §3.4:
  "after detach, no `component_*` fields remain; the op becomes inert
  provenance." A `generator` source re-runs deterministically, so the result
  is indistinguishable from a static copy.
- **This is an in-place edit at the SAME `RecordId`** — the sanctioned
  op-type swap `PlaceComponent → DetachComponent` (mirrors the existing
  Fillet⇄Chamfer swap precedent), applied via the ordinary
  `UpdateOperationParams` edit command, not a new record. The reverse
  (re-attaching a library identity to a detached body) is NOT sanctioned —
  one-directional, matching the "honest break link" framing.
- **Lineage: mints a NewBody** (`body_<opId>`) — identical publish shape to
  `PlaceComponent` (the same `body_<opId>` the swap's `RecordId` already
  produced, so the `BodyId` is unchanged across the swap).

### 7.4 Sketch solver lane

A **separate worker thread/actor** runs PlaneGCS. It follows a **latest-wins**
mailbox: drags never queue behind OCCT ops (migration plan — solver lane in V1).
Requests here are ordinary `req` frames; the worker routes them to the solver
thread by verb.

#### SketchUpsert
Upserts the authoritative sketch (plane + entities + constraints). Increments
`sketchRevision`.

```json
// req.args  (entities/constraints as in the Sketch op params, §7.3)
{ "sketchId": "sk_1", "plane": { "kind": "XY", "...": "..." },
  "entities": [ … ], "constraints": [ … ] }
// result
{ "upserted": true, "sketchId": "sk_1", "sketchRevision": 4, "dof": 2,
  "state": "UnderConstrained",    // state ∈ UnderConstrained|FullyConstrained|OverConstrained|Conflicting
  "conflicting": [],              // constraint ids in conflict (non-empty iff state=Conflicting); absent ⇒ []
  "maxResidual": 0.0,             // largest |constraint residual| after the solve, each in its OWN dimension (mm or rad) — reporting only (WP-B); absent ⇒ unmeasured
  "positions": { "e2": [10.0, 0.0] }, // optional exact point corrections relative to req.args
  "curves": { "e7": { "radius": 5.0 } }, // optional exact Circle/Arc scalar corrections
  "diagnostics": [],              // always present on success: exact-truth diagnostics (see "Typed exact truth"); [] when clean
  "entityStates": {               // PER-ENTITY state, keyed by WIRE entity id; optional, see below
    "e1": "fullyConstrained", "e2": "underConstrained", "e7": "conflicting" } }
```

`conflicting` lists the constraint ids PlaneGCS reports as mutually unsatisfiable
(the same id set `SolveDrag`/`EndGesture` emit); it is non-empty exactly when
`state == "Conflicting"` and empty otherwise. It is **optional/additive** — an
absent field parses as `[]` (all parsers tolerate the missing/unknown key).

`upserted` is `true` on every successful upsert (a failure is an error frame, not
an `upserted: false`).

**Authoritative solved geometry (ONECAD-13; additive).** A successful exact solve
reports `positions` and `curves` using the same shapes and entity keyspaces as
`EndGesture`, but relative to the coordinates and curve scalars in this request.
Every changed scalar is reported, including changes below the drag-preview
thresholds. An omitted point, curve, or member is unchanged, never zero. Empty
maps are legal when nothing changed. An existing compatible curve may carry only
unknown members, which are ignored under §4. Ellipse parameters are not reported.
The worker stores exactly this accepted pose. A failed solve retains the original
request payload in its store and omits both correction fields; its diagnostic
solver may have canonicalized the translated input. `upserted: true` acknowledges storage,
not numerical convergence. Legacy workers may omit both fields.

Rust adopts corrections atomically before publishing solve state. An authored
edit and its correction occupy one undo entry and produce one combined outcome;
a changed refresh owns a `Resolve sketch` entry, while an unchanged refresh
creates no entry. Entry adopts after capturing its session watermark; finish
adopts before minting/refreshing its Sketch record. BeginGesture and read-only
region queries do not adopt. Authoritative upserts are exclusive against active
gestures and region-query drives. A stale worker/document result or malformed,
foreign, incompatible, non-finite, or lock-violating known correction is refused
before document/history mutation. Unknown members follow §4 forward compatibility.
Recognized synthesized `<curveId>.center` handles resolve to the existing core
center point; Arc `.start`/`.end` handles are derived, never minted as points.
Derived endpoints must agree with the accepted center/radius/angles within the
approved internal arc-coupling positional budget, 1e-4 mm. Direct point versus
center alias disagreement, a shared standalone point retained independently by
the worker, or incompatible curve owners causes atomic refusal. This does not
change translation's existing independent synthesized center semantics.
BeginGesture retains a validated solved baseline without changing the document;
EndGesture applies final deltas to that baseline and publishes cumulative Begin
plus End corrections. Cancel discards the pending baseline. Preview drag policy is unchanged; exact retained-pose classification follows solver policy 2 below.

**Typed exact truth (solver policy 2, ONECAD-14).** Every exact consumer uses one
classification of the final retained pose, after numerical timeout/rollback and a
fresh, non-mutating released-rank diagnosis. Numerical convergence stays separate
from physical acceptance. Successful finite candidates with violated residuals
remain retained and their exact geometry corrections remain emitted: a consumer
must never display authored geometry while the worker retains a different pose.

`SketchUpsert` and `EndGesture` add compatible fields:

```json
{"reasons":{"constraint-id":"residualViolation"},"unassessed":[],
 "violations":[{"constraintId":"constraint-id","dimension":"mm","residual":0.001,
                "tolerance":0.0001,"normalized":10.0,"component":"constraint"}],
 "normalizedMaxResidual":10.0,
 "diagnostics":[{"code":"OP_FAILED","severity":"error","reasonCode":"residualViolation",
                 "stage":"sketchSolve","message":"…","evidence":{"…":"…"}}]}
```

A SUCCESSFUL `SketchUpsert` and a SUCCESSFUL `EndGesture` response both carry
`result.diagnostics` (the exact-truth diagnostics of the final retained pose, cap
64, `[]` when clean); on `EndGesture` a refused final target's refusal entries
come first. Readers treat an absent array as `[]`.

- `violations[].component` is `constraint` (the constraint's own residual) or
  `endpointTangency` (angular residual at a welded Tangent endpoint, evidence
  `dimension: "rad"`). The set is OPEN: Rust accepts any string (default `""`),
  so readers MUST NOT reject an unknown component.
- `conflicting` is the sorted union of actual residual violations and genuine
  positive-tag public rank groups. `reasons` maps each member to `rankConflict` or
  `residualViolation`; the latter wins when both apply. Internal tags 0 and -1
  never become public culprits. Unknown additive members remain compatible.
- `unassessed` contains constraints whose supported operands or exact residual
  cannot be read. It never automatically adds a conflicting ID. Nonfinite,
  missing, unsupported, undefined-direction or internal-integrity failures refuse
  with `OP_FAILED` before store mutation. Numerical failure without a legitimate
  residual/rank culprit also refuses; acceptable-looking DOF is insufficient.
- Length-valued readers use mm: Coincident, Horizontal, Vertical, Fixed, Midpoint,
  OnCurve, Tangent, Concentric, Equal, Distance, HorizontalDistance,
  VerticalDistance, Radius, Diameter, Symmetric, HorizontalPoints, VerticalPoints.
  Their inclusive budget is 0.0001 mm. Parallel, Perpendicular and Angle use rad
  with inclusive budget `0.0001 / L`, where `L` is the maximum participating line
  length in mm. Unrelated geometry never changes this local span.
- Explicit `TangentAtPoint` uses radians and its fixed normal branch, with
  inclusive local budget `0.0001 / max(participating line lengths, arc radii)`.
  It requires the direct structural endpoint weld described in §7.3; it is never
  interpreted as a generic entity tangent or an inferred frontend DOF count.
- Generic Tangent retains its center-to-supporting-line/curve-separation mm
  reader. Structurally welded endpoint tangency also requires undirected tangent
  alignment within `0.0001 / L` rad. Welding means shared endpoint IDs or closure
  through Coincident / supported OnCurve(point,line,Start|End), never proximity.
  Line–arc uses `L=max(lineLength,arcRadius)`; arc–arc uses `L=max(r1,r2)` because
  `Ri*|sin(delta)| <= max(r1,r2)*|delta| <= 0.0001` bounds either arc. Using the
  smaller radius would fail to bound the larger arc's endpoint displacement.
  For example, radii 1 mm and 100 mm at delta 0.00009 rad pass a smaller-radius
  angular budget but displace the larger-radius tangent by about 0.009 mm.
- Arbitrary OnCurve on a line means its infinite supporting line; on an arc it
  means the full circle. No new segment/sweep containment applies. Line–line
  Distance retains its existing post-solve reader, which is unassessed if lines
  remain nonparallel; its lowering is not redefined by this policy.
- Internal arc endpoint coupling uses 0.0001 mm. Reference-locked and explicit
  Fixed scalar integrity remains exact. Explicit Fixed targets are checked only
  after solving, so an initially displaced point may still be corrected. On
  numerical success only, finite Fixed targets normalize point coordinates
  exactly, then captured immutable reference-owned point/curve scalars are
  restored exactly. This eliminates numerical pin roundoff without changing
  constants, unknown sets, or solver tolerances; free solved scalars are retained.
  The candidate must pass finite and nonnegative-radius checks before either
  normalization; all Fixed targets (including
  duplicates), reference locks, arc coupling, residuals and fresh rank are checked
  afterward. Inconsistent targets, integrity failure or unreadable residuals
  restore the complete pre-solve pose and refuse. Finite residual violations
  remain honestly Conflicting. Numerical failure never normalizes Fixed targets
  or restores reference scalars to rescue a candidate.
  Negative Circle/Arc radii and either negative Ellipse radius are invalid
  authored or retained geometry; zero-radius semantics are unchanged. Invalid
  authored radii refuse translation, and invalid solved radii restore the complete
  pre-solve pose. Both refuse with OP_FAILED/internalCouplingFailure before store
  mutation. Integrity failures do not fabricate a user constraint blame.
- Violations carry finite nonnegative residual, positive tolerance, finite
  `normalized=residual/tolerance > 1`, and dimension `mm` or `rad`. Readers
  allow at most `8*f64::EPSILON*max(1,abs(residual/tolerance))` serialization
  rounding in normalized evidence; this does not relax a geometry budget.
  A provided normalized maximum must cover every reported violation.
  `normalizedMaxResidual` is the maximum assessed normalized residual (zero for
  no assessed constraints). No NaN/Infinity may reach JSON.
- Refusals carry `detail.diagnostics` entries with `code`, `message`,
  `severity:"error"`, `reasonCode`, and wire-ID/unassessed evidence. Diagnostics
  cap at 64; each evidence object caps at 65536 encoded bytes. Top-level detail
  fields alone cannot carry the evidence through Rust.

  Solver-lane and sketch-consuming refusals carry `stage: "sketchSolve"` and this
  closed `reasonCode` set (the `unassessed`/`violations` evidence above rides the
  same carrier):

  | `reasonCode` | Meaning |
  |---|---|
  | `residualViolation` | a constraint residual exceeds its acceptance budget (evidence: the violation object) |
  | `rankConflict` | committed constraints form an incompatible positive-tag rank group |
  | `unassessedConstraint` | exact residual evaluation is incomplete or a retained constraint residual is unreadable (evidence: `unassessed`) |
  | `numericallyUnresolved` | released rank diagnosis unavailable, or the exact solve did not converge without a legitimate culprit |
  | `branchBoundary` | a Point drag path cannot be proven to stay on the original Angle branch (no fabricated conflicting ids; the `SolveDrag` diagnostic carries no `evidence`) |
  | `internalCouplingFailure` | invalid authored/solved geometry or broken internal coupling (evidence: `entityIds`) |

  `BeginGesture` on a sketch whose typed truth is Conflicting, unassessed or
  failed is refused (`OP_FAILED`) and installs no gesture; a later `SolveDrag` or
  `EndGesture` naming that gestureId answers `REF_UNRESOLVED`. `Extrude`/`Revolve`
  profile construction and the Revolve axis sketch refuse non-admissible exact
  truth with the same diagnostics (`OP_FAILED`, `stage: "sketchSolve"`, `reasonCode`
  from the set above) instead of a bare "solve failed" message. For the Revolve
  axis sketch the LAST diagnostic's `message` is prefixed
  `Revolve: axis sketch solve failed: ` so the step message names the axis sketch;
  its `reasonCode`/`stage` are unchanged. Readers route on `reasonCode`, never on `message`.

Valid UnderConstrained and benign OverConstrained poses are admitted by
BeginGesture, SketchRegions, profile construction for Extrude/Revolve, and a
separate Revolve axis sketch. Conflicting, unassessed and failed truth refuse.
Released EndGesture always removes temporary drives and solves/reclassifies,
including `commit.finalTarget`. A refused final target restores the last accepted
pose and re-solves it. An honestly assessable retained pose returns a receipt with
refusal diagnostics and cumulative geometry; unassessed retained truth returns
`OP_FAILED`. End status precedence is conflicting, refused partial, redundant,
success. Released `state`, DOF, conflicts and reasons are fresh; `entityStates`
remains the BeginGesture echo. Preview drag mathematics is unchanged.

**`maxResidual` (legacy reporting only).** The largest readable raw residual in
each constraint's own units, evaluated on the final retained pose. It mixes units
and skips unreadable constraints, so it never gates acceptance or supplies blame.
Absent means unmeasured, never zero. `SolveDrag` does not measure it.

##### `entityStates` — the per-entity constrained state

`state` above answers for the whole sketch. `entityStates` answers for each
entity, so a frontend can colour a pinned-down line differently from the free
circle next to it **in the same `UnderConstrained` sketch**. Optional/additive
throughout: an **absent map means this worker has nothing to say**, never that
the entities are unconstrained.

- **Keyspace is the WIRE entity id space** — the same ids the request's
  `entities[]` carry and the same keyspace `SolveDrag`'s `curves` uses. An
  inline-minted point (a line endpoint, a circle/arc/ellipse center) has no wire
  id and MUST NOT appear; no other id space may leak in.
- **Values are exactly three tokens**, camelCase: `underConstrained` |
  `fullyConstrained` | `conflicting`. A reader MUST treat an unrecognized token
  as unknown, not as an error.
- **An entity ABSENT from a present map is UNKNOWN.** A reader MUST NOT default
  it to `underConstrained`. (Today only solver-unregistered entities are absent.)
- **Derivation is PlaneGCS's dependent-parameter set.** An entity is
  `fullyConstrained` iff it is registered with the solver AND neither its own
  parameters nor any parameter of a point it **owns** is still free;
  `underConstrained` iff any is. Taking the union over owned points is normative,
  not an implementation note: a `Line` owns **no parameter of its own** — its
  freedom is entirely its two endpoints' — and an `Arc` is pinned down only by
  **all NINE** of its parameters (center x/y, radius, startAngle, endAngle, and
  the x/y of its two endpoint points, which the internal arc rules couple to the
  others). Two entities sharing one free point are therefore BOTH
  `underConstrained`, which is correct: neither is pinned down.
- **There is NO per-entity DOF count, and there never will be one on this
  derivation.** PlaneGCS reports null-space MEMBERSHIP per parameter — "this
  parameter is still free" — not how many degrees of freedom an entity has. A
  count would be fabricated. `underConstrained` is the strongest honest statement
  and there is deliberately no `partiallyConstrained`.
- **`conflicting` outranks both.** An entity that a constraint in the
  `conflicting[]` set NAMES — directly, or through a point it owns — is reported
  `conflicting`. The ownership hop is required: a wire dimension on a line lowers
  to a constraint between its two endpoint POINTS, so the line is reachable no
  other way. This projection deliberately OVER-attributes (a dimension between
  two entities reds both) and is a **hint**; `conflicting[]` remains
  authoritative for WHICH constraints are at fault.
- **An `Ellipse` in the sketch omits the WHOLE map.** An ellipse is not
  registered with PlaneGCS (see the documented deviation below), so the sketch
  falls back to a naive static DOF count and **no diagnosis exists**. A worker
  MUST NOT report the entities that do happen to have an answer: the sketch they
  live in was never diagnosed, and a partial map would read as an authoritative
  one. Same rule for any future entity type the solver does not represent.
- `solverPolicyVersion` is **unchanged** by this field. It is reporting only:
  solve behaviour, solved positions and `dof` are bit-identical with and without
  it, and `entityStates` MUST NOT enter any hash, signature or fingerprint.

The `state` is computed after a full solve, by descending priority:
**`Conflicting`** (actual retained-pose residual violations or genuine rank conflicts;
published DOF is clamped to 0 for inconsistent negative-rank counts, never used
to infer satisfaction) → **`OverConstrained`** (solvable but PlaneGCS reports one or more
*benign, DOF-preserving redundant* constraints, e.g. a duplicate dimension;
`!conflicting`) → **`FullyConstrained`** (`dof == 0`, no redundancy) →
**`UnderConstrained`**. `OverConstrained` deliberately outranks
`FullyConstrained`: a redundant constraint removes no DOF, so a fully-determined
sketch (dof 0) carrying one still reports `OverConstrained` — a *warning* the
frontend/dto and the dimension tool treat as a reject signal, never a hard error
(a solution exists).

**Documented deviation — an `Ellipse` forces NAIVE dof counting.** An ellipse is
materialized like any other entity but is **not registered with the constraint
solver** (parity with OneCAD-CPP, whose solver has no ellipse binding). A sketch
containing at least one ellipse therefore reports `dof` from a static count —
Σ entity DOF (`Point` 2, `Line` 0, `Arc` 3, `Circle` 1, `Ellipse` 3, each
inline-minted center Point a further 2) − Σ constraint arity — instead of a
PlaneGCS diagnosis. An `Arc`'s two inline-minted ENDPOINT points (§7.3) each
contribute 2 the same way, but the internal arc rules that couple them live
outside `constraints[]` and so subtract nothing: a reader counting naively MUST
therefore subtract a further **4 per endpoint-bearing arc**, or the fallback
reports 4 phantom degrees of freedom per arc. (The PlaneGCS path needs no such
fix-up — there the 4 parameters and 4 equations cancel in the diagnosis.)
Consequences, all normative:
* **Redundancy is unreported.** `OverConstrained` is a PlaneGCS notion; on the
  naive path still reports actual typed residual violations and genuine mapped
  rank conflicts as `Conflicting`; without conflicts, it reports
  `FullyConstrained` (naive count == 0) or `UnderConstrained`. The
  SAME redundant constraint pair that reports `OverConstrained` without an
  ellipse reports nothing with one.
* **A redundant constraint still subtracts**, so the reported `dof` can read
  lower than the true remaining freedom (it is `max(count, 0)`).
* A clamped naive count does not certify redundancy or satisfaction. Only the
  independent typed gate can admit the retained pose; partial-subset rank
  redundancy never produces `OverConstrained` on this fallback path.
No constraint may reference an ellipse *entity*: every curve-taking kind
(`Radius`, `Diameter`, `Concentric`, `Tangent`, `Equal`, `OnCurve`) accepts only
lines/arcs/circles, so an ellipse operand is an unsupported-constraint failure
and the naive count never has to model one. A constraint on the ellipse's center
**Point** (e.g. `Fixed`, `Coincident`) is ordinary and does subtract. Lifting the
ellipse into PlaneGCS is deferred past V1.

#### BeginGesture
Opens a drag gesture against a specific sketch revision, and declares WHAT the
pointer grabbed.

```json
// req.args
{ "sketchId": "sk_1", "sketchRevision": 4, "gestureId": 51, "solverPolicyHash": "3e9a…",
  "drag": { "kind": "radius", "entity": "e7", "grab": [31.2, 4.0] } }
// result
{ "gestureId": 51, "ready": true,
  "entityStates": { "e1": "fullyConstrained", "e7": "underConstrained" } }
```

`entityStates` is the same optional/additive map `SketchUpsert` defines above,
under all of the same rules, computed for the COMMITTED sketch this gesture
opened against. It is **gesture-fixed**: `EndGesture` echoes this exact map and
`SolveDrag` does not carry it at all (see below).

The optional `drag` object is `{ "kind"?, "entity"?, "role"?, "grab"?,
"pointId"? }` and names the gesture's **target kind**:

| `kind` | `entity` | `role` | `grab` | resolves to |
|---|---|---|---|---|
| `point` | any (or `pointId`) | `start`\|`end`\|`center`\|`p0`\|`p1` | optional | one point handle |
| `arcEnd` | `Arc` | `start`\|`end`, REQUIRED | ignored | that endpoint (a real solver point, §7.3) |
| `radius` | `Circle`\|`Arc` | ignored | optional | the curve's radius parameter |
| `entityBody` | any owning ≥1 point | ignored | RECOMMENDED | every point the entity owns |

**An absent `kind` means `point`.** The pre-existing forms — `{"drag":
{"pointId": …}}` and a bare top-level `pointId` — keep their exact meaning and
are resolved FIRST; when both `pointId` and `entity` are present **on the
`point` path** (kind absent or `"point"`), `pointId` wins. A non-`point` kind
ignores `pointId` entirely — honouring it would silently degrade the gesture to
a point drag, the exact failure mode the unknown-kind rule below forbids. An
**unknown** `kind` MUST fail the request (`OP_FAILED`) and MUST NOT
degrade to `point`: degrading would move a handle the user never grabbed.

A `drag` that names no resolvable target is `REF_UNRESOLVED` — an
`entity`/`role` pair naming no point, `arcEnd` on a non-arc or on an arc with
derived (non-entity) endpoints (§7.3), `radius` on a non-curve, `entityBody` on
an entity that owns no point.

`grab` is the pointer-down position in sketch-plane coordinates. The worker
derives the per-kind offset from it **ONCE, at `BeginGesture`**, so a gesture
cannot drift as it is dragged:
* `entityBody` — the drag delta is `target − grab`, applied to each owned
  point's `BeginGesture` pose. An absent `grab` anchors on the first owned point
  in handle order (`center` < `start` < `end`, `p0` < `p1`), which teleports that
  point to the cursor.
* `radius` — the radial offset is `|grab − center| − radius`, both read at
  `BeginGesture`; absent ⇒ `0`.
* `point` — with a finite two-coordinate `grab`, retain `o = solvedHandle − grab`
  after the successful Begin exact solve. Return optional `pointOffset: [ox, oy]`;
  each target is a cursor coordinate and drives `target + o`. Absence means zero
  offset and preserves the legacy request form. Malformed Point grabs are refused.
* `arcEnd` — `grab` is ignored; the handle follows the target.

Begin responses of every kind additionally carry optional `positions` and
`curves`, relative to the stored input pose, under the same changed-member rules
as Upsert (Point-only before 2026-10-19; absent ⇒ `{}`). End deltas are relative
to that re-solved Begin pose, so omitting a non-Point Begin correction would
leave Rust and the worker store on different poses.
Rust merges its pending Upsert and Begin corrections for preview, keeping the
original complete undo/cancel memento. Begin never writes document geometry or
history. The frontend snaps the desired handle `cursor + pointOffset`, then sends
`snappedHandle − pointOffset`; a delayed Begin must resolve before pointer-up
converts the latest raw cursor.

#### SolveDrag
Latest-wins incremental solve. Superseded in-flight drags may be dropped; only the
newest `seq` per gesture must resolve.

```json
// req.args
{ "gestureId": 51, "seq": 129, "pointId": "e3.start", "target": [42.0, 19.5] }
// result
{
  "gestureId": 51, "seq": 129,
  "status": "success",       // success | partial | conflicting | redundant
  "dof": 1,
  "conflicting": [],         // constraint ids in conflict (when status=conflicting)
  "positions": { "e3.start": [42.0, 19.5], "e2.p1": [40.0, 19.5] },  // CHANGED points only
  "curves": { "e7": { "radius": 12.5 } },                            // CHANGED curve members only
  "solveMicros": 1840
}
```

`status` by descending priority: **`conflicting`** (the drag solve or the
gesture's committed sketch reports conflicting constraints) → **`redundant`**
(the solve succeeded and the committed sketch carries benign redundant
constraints, as diagnosed at `BeginGesture`) → **`success`** (converged, no
redundancy) → **`partial`** (did not converge). Redundancy is a fixed property
of the committed sketch for the whole gesture; it is NOT re-derived per drag
step (non-point kinds retain their target-specific temporary pins; a Point
step has only its selected X/Y drives). `EndGesture` instead uses the released exact-truth precedence above; a refused target is partial even when its restored pose has benign redundancy.

**`SolveDrag` does NOT carry `entityStates`, and that is normative.** A worker
MUST NOT emit it here and a consumer MUST hold the `BeginGesture` map for the
duration of the preview gesture — the same preview-fixed rule `dof`, `redundant` and
`conflicting` already follow, for a stronger reason. A drag adds no constraint,
so the answer cannot have changed; the drag's temporary tag(−1) drives are
excluded from the diagnosis Jacobian, so re-deriving buys nothing; a degenerate
mid-drag pose would make the map strobe; and it would cost bandwidth on the one
path that runs at pointer rate (~8 KB per frame at 320 entities).

`positions` reports moved POINTS only, which is not the whole result of a drag:
a `radius` gesture moves no point at all, an `arcEnd` gesture reshapes the arc's
radius and angles, and a `Tangent` propagates even a plain `point` drag into a
neighbouring curve's radius. The additive `curves` channel carries exactly that:

```json
"curves": { "e7": { "radius": 12.5 }, "e9": { "startAngle": 0.3926, "endAngle": 1.9634 } }
```

It maps a wire entity id to the members of that curve that **CHANGED**, under
the same incremental-vs-baseline discipline as `positions`: `SolveDrag` reports
the delta since the previous report for that gesture, `EndGesture` the delta
since `BeginGesture`. An entity with nothing changed is omitted; an absent
`curves` parses as `{}` (optional/additive — all parsers tolerate the missing
key). It is emitted for **every** `drag.kind`, not only `radius`. An `Ellipse` is
never reported: it is not registered with the solver (see the deviation above),
so no drag can move its parameters. Angles are radians CCW from +X and pair with
`ccw` exactly as §7.6 defines.

Three degenerate guards are NORMATIVE for both verbs:
* **Radius floor.** A `radius` target is clamped at `MIN_GEOMETRY_SIZE`
  (0.01 mm) before it reaches the solver, so a drag across the center can never
  produce a zero or negative radius. It saturates at the floor and recovers on
  the way back out — the gesture stays live rather than failing.
* **Arc sweep floor.** An `arcEnd` step, or an affected arc in a Point scalar
  component, whose solved CCW arc EXTENT falls below
  `MIN_ARC_SWEEP` (1e-3 rad) — or above `2π − MIN_ARC_SWEEP`, the same collapse
  approached from the other side once angles normalize — MUST be REFUSED: the worker restores the
  pre-step pose (positions AND curves), answers `status: "partial"`, and leaves
  the gesture OPEN. A collapsed arc cannot be recovered by dragging further, so
  the state must never be entered.
* **`entityBody` targets are ADVISORY.** They are temporary, gesture-scoped
  drives and every committed constraint outranks them. An entity that converges
  away from its target because a constraint holds it is `status: "success"`
  reporting the SOLVED positions — lagging the cursor is the CORRECT answer
  there, and only non-convergence is `partial`.

Point steps declare only the structural components of the selected X/Y unknowns.
The PlaneGCS parameter graph traverses unknown scalar parameters only; shared
constants cannot connect otherwise independent geometry. Solve, Jacobian,
diagnosis and solution application exclude inactive rows; unknown declaration
order is preserved. All scratch drives/scoped diagnosis are discarded on every
exit and full retained-pose diagnosis is restored. Group, ArcEnd, Radius and
EntityBody keep their existing drive contracts.

Point acceptance validates finite/nonnegative complete geometry before exact
Fixed point-target normalization and restoration of captured immutable reference
scalars, then verifies every Fixed target, immutable
reference scalar and internal arc coupling. This is an integrity guard, not a
new per-frame authored residual gate. A refused request restores the complete
pre-request scalar pose, leaves the gesture open and reports no changed geometry.
A subsequent accepted step and End retain the last accepted pose.

For affected authored Angle constraints, the ordered line-vector cross product
must keep its original sign across the whole linear pose path. The initial and
minimum quadratic cross product must exceed `1e-4 mm * L`, with `L` the maximum
of all participating start/end vector lengths. Endpoints and any interior
quadratic minimum are checked. Bounded subdivision (depth 8 per at-most-10
100 mm stepping intervals) may retry the solve; an ambiguous or unprovable path
is refused as `partial` with an additive `diagnostics` entry carrying
`code: "OP_FAILED"`, `severity: "error"`, `reasonCode: "branchBoundary"` and
`stage: "sketchSolve"`. It never fabricates conflicting constraint IDs. Unrelated
Angle components do not restrict a Point drag. Undefined/nonfinite arithmetic
cannot certify a path.

#### EndGesture
Pointer-up: performs the final **exact** solve (Rust commits one undo command from
its result).

```json
// req.args
{ "gestureId": 51 }
// result
{ "gestureId": 51, "status": "success", "state": "FullyConstrained", "dof": 0,
  "reasons": {}, "unassessed": [], "violations": [], "normalizedMaxResidual": 0.0,
  "diagnostics": [],   // always present: refusal diagnostics of a refused final target, then exact-truth diagnostics (cap 64)
  "conflicting": [],   // constraint ids in conflict (non-empty iff status=conflicting); absent ⇒ []
  "maxResidual": 0.0,  // own dimension (mm or rad), reporting only (WP-B), same rule as SketchUpsert; absent ⇒ unmeasured
  "positions": { /* final exact positions, changed since BeginGesture */ },
  "curves": { /* final exact curve members, changed since BeginGesture */ },
  "entityStates": { /* the gesture-fixed map, echoed from BeginGesture */ },
  "sketchRevision": 5 }
```

Scratch cancellation uses the existing verb:

```json
// req.args; cancel:true is mutually exclusive with commit
{ "gestureId": 51, "cancel": true }
// result
{ "gestureId": 51, "cancelled": true }
```

Validate the cancellation flag before taking the gesture. Cancellation disposes
scratch without solving, updating the sketch store/revision or publishing geometry.
An absent flag retains normal End semantics. Rust's separate `cancel_gesture`
IPC returns unit, invalidates its sketch solve cache and releases the lane claim;
no edit, history, solve/projection event or scheduler mutation is issued. The
frontend restores the full pre-Begin session with `solveCurrent: false` on cancel
or terminal failure. Worker epoch, document/session, active gesture and sequence
fences reject late receipts. A read-only region query cannot overwrite live scratch.

`conflicting` and typed `reasons` come only from fresh released exact truth; no
stale BeginGesture conflict fallback applies. Optional legacy omission means
`[]`. `curves` is the same additive channel `SolveDrag` defines above,
baselined at `BeginGesture` (absent ⇒ `{}`).

`entityStates` is the `BeginGesture` map, ECHOED: it is present here exactly when
it was present there and carries the same values. Solver policy 2 refreshes the
released exact rank/residual truth independently; that refresh never replaces
this preview evidence map. A caller changing constraints issues `SketchUpsert`
and receives a fresh map.

#### SketchRegions
Computes closed profile regions for a sketch (for extrude/revolve selection and
preview fill).

```json
// req.args
{ "sketchId": "sk_1" }
// result
{
  "sketchId": "sk_1", "sketchRevision": 5, "regionIdentityVersion": 3,
  "diagnostics": [ { "severity": "warning", "code": "SKETCH_ENTITY_DEGENERATE",
                     "message": "…", "stage": "profile",
                     "evidence": { "entityId": "…" } } ],   // OPTIONAL, omission-legal
  "regions": [
    {
      "regionId": "r0",
      "outerLoop": ["e1", "e2", "e3"],
      "holes": [ ["e4"] ],
      "previewTriangles": { "format": "f32xyz+u32idx", "vertexCount": 8,
        "triangleCount": 8, "holesSubtracted": 1, "bin": "region:r0" }
    }
  ]
}
// bin: [ { "name": "region:r0", "off": 0, "len": … } ]  // f32 positions then u32 indices
```

- **`regionId` derivation is NORMATIVE and cell-complete.** A region is one
  bounded planar **cell**, not merely one detector face: every closed loop is an
  independently selectable outer boundary and its immediate contained children
  are that cell's holes. A rectangle containing a circle therefore publishes
  both the rectangle-minus-circle cell and the circle-disc cell.

  A hole-free, unsplit cell retains the original byte-compatible algorithm:
  **FNV-1a-64** (offset `0xcbf29ce484222325`, prime `0x100000001b3`) over each
  outer-loop entity UUID as its 16 raw bytes in ascending order, then winding
  byte `0`, rendered `"r_%016x"`.

  Version 2 (frozen) hashes a cell with holes or an intersected source entity as one canonical UTF-8
  member string, then winding byte `0`, through the same FNV/rendering rule. The
  string is `cell-v2|outer{L}|holes{H...}`:

  - `L` is the lexicographically smallest cyclic rotation of the oriented loop's
    length-prefixed tokens (outer normalized CCW; holes CW).
  - A token is the mapped base wire UUID, followed for a fragment by its curve
    kind and start/end parameters normalized to the authored base range at 1e-9,
    then `:f` or `:r` for traversal. Tessellation indices are never identity.
  - Each hole loop is canonicalized independently; the resulting hole strings
    are sorted and length-prefixed before concatenation.

  Version 3 hashes `cell-v3` from every ordered fragment's analytic provenance
  and curve-domain-normalized source interval. Split proximity is measured as
  physical curve distance, including shortest distance across a periodic seam;
  raw curve parameters are not compared to a model-length tolerance. Supported
  Line/Circle/Arc/Ellipse fragments remain analytic. Missing, mismatched,
  non-finite, non-positive, or discontinuous provenance refuses the profile.

  The worker MUST reject duplicate canonical ids instead of publishing ambiguous
  regions or duplicate binary section names. An older outer-only id may resolve
  only when it matches exactly one current cell; zero matches is stale and
  multiple matches is ambiguous/`NeedsRepair`. Neither case may choose the first
  cell. The Rust `derive_region_id` reference remains byte-authoritative for the
  unchanged hole-free/unsplit form; the worker `RegionTable` owns the extended
  cell form.

- **Construction geometry never bounds a region.** Entities carrying
  `construction: true` (§7.3) are dropped before any loop is formed, so they
  appear in no `outerLoop`/`holes`, publish no cell of their own, and perturb no
  other cell's `regionId`. The same exclusion applies to plan-time profile
  derivation, so a region selectable here is exactly a region an op can extrude.
  **`construction` is the ONLY entity flag with this effect** — in particular
  `referenceLocked: true` (§7.3) geometry participates in loop detection exactly
  like free geometry.

- **`previewTriangles` SUBTRACTS the region's holes** (changed 2026-07-26 — see
  [Changelog](#14-changelog)). The fill MUST cover exactly the material the
  kernel builds a face from, because it is the geometry consumers use both to
  draw the extrude/revolve preview and to hit-test a region: filling a hole made
  the preview disagree with the committed solid AND made a click inside a hole
  select the enclosing region. `vertexCount` therefore covers the outer loop's
  vertices followed by each subtracted hole's vertices.

  **Triangulation topology is normative for consumers that recover rings.** Any
  internal bridging a producer uses to merge holes into one loop MUST leave every
  bridge segment shared by exactly two triangles, so the only edges used by
  exactly ONE triangle are the real outer and hole boundaries. Consumers derive
  the extrusion rings from that property (`prismPreview.profileFromRegion`); a
  bridge that read as a boundary edge would fabricate a wall. The reference
  implementation is `worker/src/loop/PolygonFill.cpp`.

- `holesSubtracted` (additive, optional for compatibility) reports how many
  holes the fill removed. Producers MUST NOT publish a region when the value
  would be below `holes.length`; required-hole triangulation/build failure is an
  operation failure. Consumers that receive the field MUST reject an incomplete
  fill rather than preview or hit-test different material.

  **A producer MUST fail closed on a partial triangulation.** An ear-clip (or
  equivalent) pass that stalls on a degenerate loop and cannot consume the whole
  merged boundary MUST fail the `SketchRegions` request rather than publish the
  partial triangle list — a partial fill reads as a wrong boundary to the
  ring-recovery consumers above.

- **Region identity version.** `SketchRegions` emits
  `regionIdentityVersion: 3` for new authoring. A persisted V1 or V2 record keeps
  that version through load/save/re-edit/undo/reopen; neither bytes nor lookup
  behavior migrate implicitly. V2 keeps its frozen raw-parameter behavior. V3
  requires one exact `cell-v3` id for the ID channel and fails closed on it: zero
  matches is stale, two or more is ambiguous, and neither ever picks a cell. An
  op that ALSO carries a §7.3 `regionAnchor` may, on a zero-match only, bind the
  unique cell containing that anchor and MUST announce it with the
  `REGION_REBOUND_BY_ANCHOR` warning; an ambiguous id never reaches the anchor,
  and a bind through the anchor never rewrites the stored id. A record without an
  anchor — every persisted V1 and V2 record, and every V3 record authored before
  this field existed — behaves exactly as before, so no persisted lookup behavior
  migrates implicitly. An absent persisted version
  is V1 and keeps its legacy first-region fallback. A future explicit migration
  may proceed only when every old region maps uniquely; ambiguity aborts it.

- **Exact fragment BReps.** Supported Line/Circle/Arc/Ellipse fragments are
  intersected with `Geom2dAPI_InterCurveCurve`, then built as trimmed analytic
  BRep edges with shared endpoints. Tessellation remains only for planar walk,
  containment, and preview fill; it is never a committed fragment edge. Positive
  overlap/coincidence refuses; point tangencies collapse to one split. `previewTriangles` is a
  tessellation in **both** cases (region area/fill for an ellipse is a sampled
  polygon and therefore slightly under-reports the analytic π·a·b); it is
  display/selection evidence, never committed topology.

- **`diagnostics` (ADDITIVE, OPTIONAL, omission-legal) — the profile refusal says
  WHICH entities are at fault.** Added 2026-09-09 (WP-S1); before it `SketchRegions`
  had no diagnostics channel at all and every refusal crossed the wire as one opaque
  sentence, so a user whose profile was refused had nothing to act on. Two halves:

  - **On success**, the result MAY carry `diagnostics: [ … ]` in the same bounded
    shape a `planStep` diagnostic uses ([§7.2](#72-regen--executeplan)) — `severity`, `code`,
    `message`, optional `stage`, `reasonCode`, `evidence`. This is the channel
    `SKETCH_ENTITY_DEGENERATE` ([§7.3](#73-op-payload-schemas-vertical-slice)) was
    previously unable to reach: a dropped degenerate entity is now visible in sketch
    mode, not only on the modeling path. Absent means "nothing to report"; a reader
    that does not understand an entry ignores it.
  - **On refusal**, the reason rides `detail.diagnostics[].reasonCode` with
    `evidence.entityIds`. **The refusal MUST NOT introduce a new top-level
    `error.code`** — [§8](#8-error-taxonomy) states the taxonomy is closed and
    `onecad-protocol/src/messages.rs` parses `error.code` into a plain enum with no
    catch-all arm. The consequence is not local: an unrecognised value fails the whole
    `RespFrame`, and the client treats a malformed envelope as a desynchronised stream
    and fails **every** in-flight request, not just this one. A refused profile must
    never cost the connection. The terminal error therefore keeps its existing §8
    code — `OP_FAILED` for a profile refusal, `REF_UNRESOLVED` for an unresolved
    sketch id — and no code is added.

  `reasonCode` is a SMALL closed set, not one code per message string. The producer's
  human sentence stays in `message` and in the stderr log; the code is what a consumer
  routes on:

  | `reasonCode` | Meaning | `evidence` |
  |---|---|---|
  | `SKETCH_PROFILE_OVERLAPPING_CURVES` | two sources share one analytic support and overlap over a positive interval (a duplicate line, a segment drawn back over another). A point tangency is NOT this — it collapses to one split. | `entityIds`: exactly the two base entities |
  | `SKETCH_PROFILE_DISCONTINUOUS` | an exact fragment is not continuous over its own interval | `entityIds`: the one base entity |
  | `SKETCH_PROFILE_LIMIT_EXCEEDED` | an analytic-source, curve-pair or fragment ceiling was passed | `limitName`, `limit`, `measured` |
  | `SKETCH_PROFILE_REFINEMENT_FAILED` | a refinement step could not parameterize, measure or preserve provenance for a source or a pair | `entityIds` when a source or pair is in scope, else omitted |
  | `SKETCH_PROFILE_GRAPH_BUILD_FAILED` | the adjacency graph could not be built at all | omitted |

  **Every refusal entry MUST carry the three fields §7.2 makes required** —
  `severity: "error"`, a `code` equal to the terminal `error.code`, and a non-empty
  `message` (the producer's own sentence) — plus `stage: "profile"`. A reader DROPS an
  entry that is missing any of them, so a producer that emits only `reasonCode` and
  `evidence` publishes nothing at all. The §7.2 bounds apply verbatim to this carrier:
  ≤64 entries, `code` ≤128 B, `message` ≤4096 B, `stage` ≤64 B, `reasonCode` ≤64 B,
  `evidence` ≤64 KiB encoded.

  **`reasonCode` stays OPTIONAL here, exactly as §7.2 defines it** — absent means this
  producer made no claim. WP-S1 scopes the codes above to the loop-detector refusal
  surface; the solver lane's own refusals (unknown sketch id, wire translation, a
  non-converged solve, hole triangulation, an incomplete fill, a duplicate binary
  section) carry none and are unchanged.

  **`entityIds` are WIRE entity ids, and the producer does not have them at the point
  of refusal.** The detector works in an INTERNAL id space and splits a source into
  fragments; the internal→wire mapping is the `mapBaseEdge` seam the advisory warnings
  already go through. A refusal MUST be mapped through that same seam. Publishing a
  raw internal or fragment id would look right and resolve to nothing, which is worse
  than saying nothing: a producer that cannot map a base entity MUST omit `entityIds`.
  Where a pair is reported, order is **ascending by source index** — in wire terms, by
  the entity's position in the request's `entities` array, which the translation
  preserves — so a consumer and a fixture can both rely on it.

  **A singular `entityId` means exactly-one-by-construction; a plural `entityIds` means
  variable cardinality.** The two coexist deliberately — `SKETCH_ENTITY_DEGENERATE`
  keeps its singular form. Do not unify them.

  **Advisory findings survive a refusal.** The modeling path already pushes the
  degenerate-entity advisories BEFORE it checks for failure, on the rule that they are
  often *why* it refused; a `SketchRegions` refusal MAY likewise carry those
  `SKETCH_ENTITY_DEGENERATE` entries in `detail.diagnostics[]` alongside the refusal
  entry, and MUST NOT drop them to make room for it.

  **Cancellation is not specified here.** It is unreachable for `SketchRegions` at this
  build — the solver lane does not plumb the job's cancel token into the detector, so
  every internal cancellation refusal is dead on the wire — and the Rust `Cancelled`
  error carries no diagnostics field to hold one. No reason code is minted for it.

  The refusal itself is **unchanged**: this bullet adds evidence, it does not widen or
  narrow what `SketchRegions` accepts. A profile refused before this field existed is
  refused after it, for the same reason, with the same `message`.

### 7.5 Element identity

#### QueryMassProperties

Read-only exact kernel mass properties for one body (GProp over the head
snapshot — no fence, no scratch, no session mutation; addressed like the other
§7.5 read verbs). Added 2026-08-02 (WP-C measure upgrades).

```json
// req.args
{ "bodyId": "body_3" }
// result
{ "volume": 15000.0, "surfaceArea": 4300.0,
  "centroid": [10.0, 5.0, 7.5],
  "principalMoments": [1.2e6, 3.4e6, 3.9e6],
  "principalAxes": [[1,0,0],[0,1,0],[0,0,1]] }
```

- Units: mm³ / mm² / mm; moments are volume-integrals (mm⁵) about the
  centroid — density-free (the app has no material system; a consumer
  multiplies by density). `principalAxes` rows are unit vectors, right-handed,
  paired with `principalMoments` in order.
- Unknown `bodyId` ⇒ `REF_UNRESOLVED` error resp (recoverable).

#### QueryBodyTopology

Read-only exact BRep topology counts for one body. This is deliberately separate
from `Tessellate`: faceting LOD must never change a corpus oracle.

```json
// req.args
{ "bodyId": "body_3" }
// result
{ "solidCount": 1, "faceCount": 6 }
```

- Counts are `TopExp` counts over the current head body BRep; no fence, scratch,
  session mutation, or identity minting.
- Unknown or absent `bodyId` ⇒ recoverable `REF_UNRESOLVED` error response.

#### AcquireElementIds
Promotes snapshot-scoped TopoKeys to persistent, globally-unique `ElementId`s
(**ID-on-demand**). ElementIds do **not** embed `BodyId`.

```json
// req.args
{ "snapshotId": 5012, "bodyId": "body_3",
  "picks": [ { "topoKey": "f:22", "anchor": { "worldPoint": [1,2,3], "surfaceUv": [0.5,0.5] } } ] }
// worker result: authoritative evidence; elementId is present only for an existing binding
{ "ids": [ { "topoKey": "f:22", "elementId": "", "bodyId": "body_3", "kind": "face",
             "descriptor": { … }, "anchor": { … } } ] }
```

A `snapshotId` that is present and does not equal the worker's current head
snapshot MUST be refused with `REF_UNRESOLVED` (a `TopoKey` is snapshot-scoped
evidence ([§9](#9-needsrepair-payload)), so promoting a pick taken against a
superseded snapshot would mint a persistent id for an arbitrary element); an
absent `snapshotId` is "no claim" and is resolved against the head.

A non-empty `topoKey` is authoritative evidence. If it does not resolve on the
addressed body, that pick is omitted; its anchor MUST NOT retarget it to nearby
geometry. Legacy picks that omit `topoKey` may use `anchor.worldPoint`, but only
when the nearest sub-shape of the requested kind is unique at the body's
acquisition tolerance: `max(authoringResolution, 2 × inputTolerance)`. The factor
two conservatively accounts for the independent tolerance intervals of the best
candidate and runner-up. Shared topology is deduplicated by OCCT identity, while
distinct congruent shapes remain competitors. An equal-distance/shared-boundary
result, a failed/non-finite distance calculation, or a present non-string
`topoKey` is ambiguous/invalid and is omitted. Rust treats any `ids[]` count
mismatch as an atomic promotion refusal.

`AcquireElementIds` is read-only. `elementId` is **minted by Rust**, not the
worker: the worker returns authoritative `topoKey → (bodyId, kind, descriptor,
anchor)` evidence and any already-installed id. Rust reuses that id or mints its
own, then MUST complete [`BindElementIds`](#bindelementids) against the echoed
head before a promotion command returns the id to the frontend. When Rust already
holds an id for the same stable element, it supplies that id to the bind step
(Invariant 1: an ElementId never changes because geometry changed).

#### Critical imported-face source identity (`importSourceIdentityV1`)

Document schema 4 reserves optional `importSourceIdentity` on a semantic element
reference and its persisted element-index entry. Absence retains legacy
resolution. Presence is critical: null, malformed fields, unknown versions,
unsupported source address forms or missing capability MUST be refused. The
worker emits the field from `AcquireElementIds` only when its source-to-live-face
mapping is proven. A held legacy ID remains uncertified; an already-critical ID
retains its certificate, and an unbound pick may offer a certificate for Rust's
subsequent mint-and-bind transaction. Rust stores the certificate
unchanged, fences its admission, and includes it when binding and resolving the
reference. Core document body IDs are UUIDs; the worker wire uses the normal
`body_<uuid>[:child]` form and the authoritative body-ID mapping.

```json
{
  "version": 1,
  "sourceSha256": "<64 lowercase hex digits>",
  "codec": "step",
  "codecVersion": "occt-step-stream-v1",
  "readerPolicy": "step-v1",
  "kernelFingerprint": "<16 lowercase hex digits>",
  "producerRecordId": "<record UUID>",
  "bodyId": "body_<UUID>",
  "unitScaleBits": "3ff0000000000000",
  "sourceAddress": {
    "kind": "step", "rootEntityLabel": 5850,
    "occurrencePath": [], "faceEntityLabel": 3042
  }
}
```

V1 STEP labels are positive entity labels in the captured source, not OCCT
traversal indices. XBF uses `codec: "xbf"`, `codecVersion: "12"`,
`readerPolicy: "xbf-v12"`, and `sourceAddress: {"kind":"xbf", "rootLabel":
"0:1:1:1", "occurrencePath":[], "faceLabel":"0:1:1:1:7"}` for explicit
persisted labels. The face label must be under the root label. V1 admits only
empty occurrence paths; BREP addresses and nested occurrences remain unsupported.
The scale is the 16-digit hexadecimal IEEE-754 bits of a finite positive scale.
The kernel fingerprint is the fingerprint of the worker on this connection.

The SHA-256 MUST cover the exact immutable bytes passed to the reader, not a
filename or an independently reread path. A source claim is usable only when the
producer proves a unique source-to-output face mapping through every relevant
transfer, sewing, healing, placement and scaling step, scoped to the exact
producer and output body. Ambiguous, deleted, split, merged or unproven mappings
MUST NOT be certified. A source-addressed reference never falls back to a direct
primary hit, an ordinal or descriptor scoring when its certificate is absent,
stale, malformed or inconsistent with the current live source claim. It fails
closed as repair/refusal. Uncertified references retain existing ladder behavior
and the existing score/margin thresholds; `refsPolicy` is unchanged.

`ResolveRefs` is read-only. A valid certificate with one live exact image may
return `autoBind`, its exact current `topoKey`, and an empty `elementId` before
that ID is critically bound. This is a candidate for the subsequent explicit,
snapshot-fenced `BindElementIds`, not a binding or descriptor fallback. An
existing certified binding may return `unchanged`. Query and resolution do not
upgrade legacy IDs or mutate the partition. Critical binding while a prepared
candidate exists is refused so later acceptance cannot erase new tombstones.

Once an ID has been critically bound in a worker session, omission of its
certificate is refused even after its live face disappears. On a fresh session,
absence on a previously unknown ID is indistinguishable from legacy intent;
Rust must restore the persisted critical authority with its certificate before
use. This capability does not promise to detect a stripped certificate before
the worker has received that authority.

All certified references to one source face must use the same `ElementId`.
Distinct IDs claiming the same certified face MUST cause atomic refusal across
both the current binding batch and already-owned or staged identities. Repeated
copies of the same ID remain legal. The identity and its source blob, when
available, survive save/reopen even when the producer has been removed or the
certificate is no longer live; the stale reference can then be repaired without
silently changing its intent. Unavailable source blobs do not make a degraded
document unsaveable. Worker implementation and full replay qualification remain
separate from this schema contract.

Owned source-identity metadata has a 16 MiB worker-process admission budget.
Producer batches and immutable live-row/binding allocations retain reservations
through their last owner; checkpoint aliases do not duplicate the charge.
Critical tombstones retain identity metadata, not obsolete OCCT face handles.
Optional new claims may be omitted with an explicit diagnostic on exhaustion;
an existing certified reference without its live proof still fails closed.
This budget excludes OCCT/OCAF internals, geometry and total process RSS; it
does not qualify those allocations or replace existing geometry/resource caps.

`descriptor.originSlot` (OPTIONAL, added 2026-10-21, ONECAD-361) is
`{recordId, slot}`, present only when the element's live topology-owner claim
is Known and carries a slot (today: an element one point of a §7.3 V3 Hole
created; `slot` is that point's `id`). Rust stores the descriptor verbatim in
the ref's `intent`; the member is evidence that narrows the §10 candidate pool,
never identity. Absent ⇒ no slot claim.

`descriptor.generatorSlot` (OPTIONAL, added 2026-11-04) is `{recordId, slot}`,
present only when the element's live claim is Known, Generator-scoped (§7.3
Extrude "Generator slots") and carries a slot. Same handling as `originSlot`:
Rust stores it verbatim in `intent`; it is evidence that gates §10 narrowing,
never identity, and is distinct from `originSlot` (a Hole point). Older workers
ignore the member. FeaturePattern rewrites it to the instance virtual opId when
the producer is a selected source and ERASES it otherwise (unlike `originSlot`,
which keeps an unselected producer); a ref on a shared host face keeps it
unchanged.

#### BindElementIds

Internal Rust→worker completion of ID-on-demand promotion. It installs
Rust-minted ids into the authoritative current-head `ElementMapPartition`; it is
not a frontend authoring verb.

```json
// req.args
{ "snapshotId": 5012,
  "bindings": [
    { "elementId": "el_00000000000004a1", "bodyId": "body_3",
      "topoKey": "f:22", "kind": "face",
      "anchor": { … } }
  ] }
// result
{ "bound": [
    { "elementId": "el_00000000000004a1", "bodyId": "body_3",
      "topoKey": "f:22", "kind": "face" }
  ] }
```

- `snapshotId` is REQUIRED and MUST equal the worker head. A mismatch returns
  `REF_UNRESOLVED` with requested/head detail and changes nothing.
- The worker validates the whole batch against one locked published-head view:
  body and TopoKey exist there; TopoKey kind agrees with the OCCT shape kind;
  every `ElementId` is well formed; and neither the batch nor the head maps an id
  or topology element inconsistently. The worker recomputes the descriptor from
  that exact current-head shape; descriptor evidence is never trusted back from
  Rust. Validation failure changes nothing.
- Installation is atomic. Only after every entry validates does the worker
  publish every binding into the current head partition. Geometry,
  `snapshotId`, signatures, and meshes do not change. A subsequent
  `QueryElement(elementId)` or `ResolveRefs` on that head MUST observe the whole
  batch, never a prefix.
- The request is idempotent only for an exact existing identity binding: same
  snapshot, id, body, TopoKey, kind, and shape succeeds as a no-op and does not
  overwrite its stored descriptor/anchor. Reusing an id for different identity,
  binding one topology element to another id, or conflicting duplicate entries
  fails closed; it MUST NOT overwrite an existing mapping. The successful
  `bound[]` response preserves request order and exactly echoes each accepted
  `elementId`, `bodyId`, `topoKey`, and `kind`; Rust MUST validate that exact echo
  before treating promotion as committed.

Thus a promotion is `AcquireElementIds → Rust mint/reuse → BindElementIds` as one
Rust-side transaction. Rust inserts only the minted/reused id and forwards the
worker's body, TopoKey, kind, and anchor unchanged. It MUST NOT update its
promotion cache or return the promoted refs until the bind succeeds; a bind
refusal leaves the Rust cache and frontend unchanged. This establishes
REF-FRESH-1: a freshly promoted ref resolves directly and uniquely on the same
unchanged head.

#### QueryElement
Looks up an element's current binding within a snapshot (no mutation).

```json
// req.args
{ "snapshotId": 5012, "elementId": "el_…4a1" }   // or { "snapshotId", "topoKey", "bodyId" }
// result
{ "elementId": "el_…4a1", "topoKey": "f:22", "bodyId": "body_3", "kind": "face",
  "descriptor": { … }, "anchor": { … }, "present": true }
```

#### ResolveRefs
**Dry-run** ladder execution for repair dialogs — returns full evidence per ref
without binding anything.

```json
// req.args
{ "snapshotId": 5012,
  "editContext": { "postUpstreamEdit": true },   // optional — see below
  "refs": [ { "refId": "op_5.input0", "primary": {…}, "intent": {…}, "anchor": {…} } ] }
// result
{ "resolutions": [
    { "snapshotId": 5012, "revision": 44, "refId": "op_5.input0", "bodyId": "body_3",
      "outcome": "autoBind", "elementId": "el_…", "score": 0.94, "margin": 0.31 },
    { "snapshotId": 5012, "revision": 44, "refId": "op_5.input1", "bodyId": "body_3",
      "outcome": "needsRepair", "needsRepair": { /* §9 */ } }
] }
```

`outcome` ∈ `autoBind` | `needsRepair` | `unchanged`.
Every resolution carries the exact `snapshotId`, document `revision`, `refId`, and
the `bodyId` used to enumerate candidates when one exists. An echoed `bodyId` MUST
equal that ref's primary body. Body omission is allowed only for a non-promotable
`needsRepair` missing-body result with no candidates. A client MUST cache a
candidate set by `{revision, snapshotId, refId}` and MUST promote its TopoKeys only
against that echoed snapshot; a mismatch requires a fresh resolve, never ordinal reuse.

The echo is per-RESOLUTION and mandatory on every branch, `needsRepair` included — a
failed resolution still has to say which head it failed against. `snapshotId` is the
snapshot the ladder actually ran on (the request's when it names one, else the head)
and `revision` is the document revision that head last accepted; `bodyId` is present
only when a body was there to enumerate. **Rust MUST validate the echo before a
resolution is used**: request order preserved, one resolution per requested ref, and
`snapshotId` equal to the requested snapshot, valid revision evidence, and actual
worker provenance preserved — a resolution computed against another
snapshot, filed under the requested one, is precisely the stale-candidate mis-bind
this rule exists to prevent. `documentRevision` remains a Rust-owned advisory stamp
(D4), so the echoed `revision` is evidence about the engine's head, not a value the
client keys its own candidate cache by.

**`editContext` (OPTIONAL, capability `resolveRefs.editContext`) — the edit-context
declaration (ONECAD-537).** `{"postUpstreamEdit": true}` declares that the stored
`anchor` of EVERY ref in the request may predate an upstream content edit the
resolved head already reflects. The worker then applies the
[§10](#10-resolution-ladder) edit-scoped descriptor-tie veto to every ref the
descriptor ladder resolves, exactly as `ExecutePlan` does for a ref owned by a step
after `editedFrom` (§7.2): a congruent twin the anchor would have separated is
`needsRepair` reason `ambiguous`, never `autoBind`. It carries no fencing, changes no
geometry, binds nothing, and does not touch the direct-hit `unchanged` lane or the
certified-source lane. The context is per REQUEST: a client resolving a mix of
current and stale anchors sends them as two requests. `postUpstreamEdit: false`, an
`editContext` without `postUpstreamEdit`, and an absent `editContext` all mean no
context — byte for byte the dry run above. Rust omits the key entirely when no
resolved ref needs it, so a context-free request is unchanged on the wire.

Rust decides per ref. The persisted-id and projection-source rebinds send the
context for an index entry marked `anchorStale`. A repair-dialog dry run sends an op
input's OWN stored anchor, so it goes context-free only when the persisted index
entry of its `primary` is on the same body, is not stale and holds that same anchor;
a missing `primary`, entry or anchor, a staged-only entry and a different anchor all
get the context. Consequence: an **anchor-only ref** (no `intent.descriptor`) that is
not proven fresh is refused as `ambiguous` whenever its body offers two or more
candidates of its kind, because nothing but the anchor separates them. One
exception: the seed edge of a standing [§9](#9-needsrepair-payload)
`legacyReferenceFace` item with no index entry goes context-free while no edit is
waiting to be published, because the op emits that item only after the plan bound the
same ref on the same geometry.

Embedded definitions follow the same per-entry rule. Copying the root retains its
current evidence, including pending edits. A definition edit marks affected anchors
before the next save, even if its isolated replay has yet to run. A final in-place
transform affects its targets. For a depth-only change to a final fixed circular
cut, a face pick proven outside the changed volume keeps its previous freshness.
Neither exemption clears a stale mark. A verified translation can supply new
evidence from a fresh predecessor. A worker unable to resolve the edit context
cannot publish the edited component. These are client rules for the existing
request and require no new wire fields.

Unlike `ExecutePlan.editedFrom`, a PRESENT malformed value (`editContext` not an
object, or `postUpstreamEdit` not a boolean) is refused with `PROTOCOL_ERROR`: the
field only ever makes the ladder stricter, so reading it as absent would silently
re-enable the anchor tie-break. A worker that honours the field announces
`resolveRefs.editContext` in `hello.capabilities` ([§6](#6-handshake));
a client MUST NOT send `editContext` to a worker that does not, and MUST NOT fall back
to a context-free resolution of a stale anchor — those refs stay unresolved. The
persisted-id rebind still keeps the answers of its context-free request. A repair-dialog
dry run is all or nothing instead: when any ref of the batch needs the context, the whole
call fails and the answers for its proven-fresh refs are dropped.

#### ClassifyElement

Read-only surface/curve classification of a picked face or edge, plus a
seatable geometric frame — the Component Library placement solver's
interactive hover query (WP-0.1; spec §5.2). Addressed like `QueryElement`
(`elementId`, or `{bodyId, topoKey}`), but **no `snapshotId`**: unlike
`QueryElement`'s pick-time addressing (Invariant 4), this verb is
continuously re-issued against a live drag gesture, so it always reads the
current head — the same choice `QueryMassProperties` makes. It does not
fence, prepare, accept, discard, or mint anything.

```json
// req.args
{ "bodyId": "body_3", "elementId": "el_…4a1" }   // or { "bodyId", "topoKey" }
// result — a planar face
{ "present": true, "kind": "face", "surfaceType": "plane",
  "frame": { "origin": [10.0, 5.0, 0.0], "normal": [0.0, 0.0, 1.0] } }
// result — a cylindrical face
{ "present": true, "kind": "face", "surfaceType": "cylinder",
  "frame": { "origin": [10.0, 5.0, 0.0], "axis": [0.0, 0.0, 1.0], "radius": 3.0,
             "sidedness": "hole" } }                                  // sidedness optional (WP-I)
// result — a circular edge (a hole rim)
{ "present": true, "kind": "edge", "curveType": "circle",
  "frame": { "origin": [10.0, 5.0, 0.0], "axis": [0.0, 0.0, 1.0], "radius": 3.0 } }
// result — absent
{ "present": false }
```

- `kind` ∈ `face` | `edge` | `other`. `surfaceType` ∈ `plane` | `cylinder` |
  `cone` | `sphere` | `torus` | `other` (present only when `kind === "face"`).
  `curveType` ∈ `line` | `circle` | `ellipse` | `other` (present only when
  `kind === "edge"`).
- `frame` is present only for the kinds a mate solver can seat against —
  plane, cylinder, line, circle — and absent for everything else (a torus
  face, an ellipse edge, `kind: "other"`). A plane frame carries `normal`; a
  cylinder/circle/line frame carries `axis` (never both on the same frame).
  `radius` is present only for cylinder and circle frames.
- `sidedness` ∈ `pin` | `hole` (OPTIONAL, kernel-hardening WP-I, 2026-09-04;
  cylinder FACE frames only): whether the solid lies inside the cylinder (`pin`,
  a boss or shaft) or outside it (`hole`). Measured with the §10 v4 `outward`
  evaluation against the face's instance in its body: `outward · radial > 0` ⇒
  `pin`, the radial direction pointing FROM the evaluation point's projection
  on the axis line TO the evaluation point (so a solid boss reads `pin`, a bore
  reads `hole`). It needs the face's INSTANCE in its body
  (history lists hand back neutral orientation), so a caller that classifies a
  bare shape cannot produce it: the verb handler and the re-seat path both
  classify with the body at hand, through one shared function. Absent when the
  body context is unavailable. `axis` is the surface's PARAMETRIC axis (`gp_Cylinder::Axis()`), deliberately NOT
  orientation-normalized — a cylindrical face has no intrinsic axial sign; §7.3
  `mate.targetAxis` freezes this value as evidence.
- A stale or absent reference resolves `{ "present": false }` — an ANSWER,
  not an error, matching `ProjectFaceBoundary`'s convention.
- Distinct from `QueryElement`'s descriptor: that one's `normal` is a face's
  surface normal at its UV midpoint, which is **not** an axis for a
  cylinder, and it carries no radius at all. `ClassifyElement` exists
  specifically for the frames a concentric/flush mate needs.

### 7.6 Geometry

#### PreviewOp
**Drag-time preview.** Runs ONE candidate op against a **throwaway copy** of the
session head and returns the resulting bodies' MESH1. Nothing is committed.

```json
// req.args
{ "op": { "opType": "Extrude", "opId": "preview_cut", "inputs": [ … ],
          "params": { "sketchId": "sk_1", "regionId": "r_…", … } },
  "sketchId": "sk_1",          // optional: seed this profile sketch (see below)
  "expectedSnapshotId": 5012,  // optional stale-head guard
  "lod": "coarse" }
// result
{ "snapshotId": 5012,          // the HEAD's id — a preview creates no snapshot
  "bodyEvents": [ { "kind": "modified", "bodyId": "body_3" } ],
  "changedBodies": ["body_3"],
  "deletedBodies": [],
  "needsRepair": [],
  "meshes": [ { "bodyId": "body_3", "bin": "mesh:body_3", … } ],   // §7.6 handles
  "matePlacement": { "translate": [0, 0, 5] } }   // OPTIONAL, mated PlaceComponent only
```

- **`matePlacement` (OPTIONAL, 2026-11-01).** Present IFF the candidate op is a
  `PlaceComponent` whose `params.mate` resolved `AutoBind` in this preview, whether
  or not the recomputed seat moved (unlike [§7.2 `planStep.matePlacement`](#72-regen),
  which stays "only when moved"). The value has the exact `FrozenPlacement` shape of
  the solved seat. It lets a client commit a "Copy" placement (`DetachComponent`) at
  the exact mate-snapped transform instead of the unsnapped draft. Absent on every
  other op, on an unmated op, and on an unresolved or halted mate (no target object,
  `NeedsRepair`, `mateAxisReversed`, `mateSeatOffFace`), so the result of every other
  preview is byte-identical.
  Additive under the §4 unknown-key-ignored rule: no `protocolVersion` bump and no
  hello capability (an older worker simply omits it; a client then has no snapped
  placement and MUST refuse a mated copy rather than use the draft).

- `op` is the same **canonical worker operation** used inside `ExecutePlan`:
  profile binding is flat `params.sketchId`/`params.regionId`, body-bearing
  fields use worker `body_<uuid>` form, and inputs have already passed the shared
  Rust lowering. Preview callers MUST NOT maintain a second ad-hoc mapper.
- When supplied, `expectedSnapshotId` MUST equal the current head snapshot or the
  preview fails recoverably with `error.code:"STALE_PREVIEW"` ([§8](#8-error-taxonomy)).
  The code is normative — consumers MUST route on it, never on the message text.
  This prevents an old drag response from rendering against a newer document head.
- **A preview is INVISIBLE to fencing.** It MUST NOT fence, prepare, accept or
  discard: the head bodies, element-map partition, `historyPrefixHash`,
  `snapshotId`, `documentRevision` and `workerEpoch` are all unchanged
  afterwards, and no scratch is left behind. Implementations take the
  fencing-free head copy (the same one the §7.5 identity verbs use), **not** the
  `ExecutePlan` fence-and-clone path — that reserves a prepared snapshot id.
- `snapshotId` echoes the CURRENT head. A preview has no snapshot of its own, and
  reporting a fresh id would name something no other verb knows.
- **Only the bodies the op created or modified** are tessellated and returned.
  `bodyEvents` carries the full candidate lifecycle; `deletedBodies` names
  deletions that cannot have a mesh. A drag re-issues this per frame, so
  re-shipping untouched bodies is not allowed.
- `sketchId` seeds the profile sketch from the committed sketch store. A real
  plan materializes its profile from its own preceding `Sketch` op; a preview has
  no plan, so the caller names it. Absent/unknown ⇒ `REF_UNRESOLVED`.
- Candidate execution uses the same input-resolution, operation,
  `NeedsRepair`, cancellation and rollback routine as an `ExecutePlan` step.
  `NeedsRepair` returns an otherwise-empty successful result with evidence;
  other failures are normal errors (`OP_FAILED` / `UNSUPPORTED` /
  `GEOMETRY_INVALID`), never partial mutation. Callers may retain the last good
  mesh for a transient geometric miss, but structural binding failures must be
  surfaced and must disable commit.
- A failed preview MAY carry the same bounded `diagnostics[]` as its candidate
  `ExecutePlan` step under `error.detail.diagnostics`. The arrays MUST be
  byte-equivalent for the same candidate. `error.code` remains the §8 taxonomy
  code; operation-specific `FILLET_*` values are diagnostic codes only.
- **Byte-equivalence includes `reasonCode`, and "the same candidate" includes its
  validation tier.** A preview runs the Tier A evidence set for responsiveness
  while commit runs the operation's authoritative tier, so a Tier B-only branch —
  `PUBLICATION_SELF_INTERFERENCE`, and `PUBLICATION_OPEN_MANIFOLD` on an operation
  whose closed-manifold requirement is tier-derived — can refuse at commit after
  the preview published. That divergence is expected and is NOT an equivalence
  violation: the two runs are different candidates. Making the reason
  machine-readable is what lets a caller tell "the preview lied" from "the deeper
  tier found something the shallow one never looked for".
- **Lane.** This is kernel-lane work; it shares the OCCT single-writer thread
  with `ExecutePlan`. It deliberately does NOT ride the solver lane, whose
  latest-wins coalescing is specific to `SolveDrag`. Callers are expected to bound
  their own in-flight previews (the reference client keeps ≤1 per preview session
  and discards stale epochs).

#### PreviewPlan
**Edit preview (ONECAD-369).** Replays an `ExecutePlan`-shaped op list from an
**empty base** — the edited feature plus every downstream feature — and returns
the candidate body set with meshes for the bodies that differ from the head.
Nothing is prepared, committed or discarded. Advertised as the hello capability
`"plan.preview"`; a client MUST NOT send the verb to a worker that does not
advertise it (an old worker answers an unknown verb with `PROTOCOL_ERROR`).

```json
// req.args
{ "jobId": 91,                      // Rust-minted; event stamp + crash attribution only
  "workerEpoch": 3,                 // REQUIRED; ≠ head ⇒ STALE_PREVIEW
  "expectedSnapshotId": 5012,       // REQUIRED; ≠ head ⇒ STALE_PREVIEW
  "prefixHashes": ["…"],            // as ExecutePlan (opaque; crash journal only)
  "policyVersions": { … }, "editedFrom": 4, "targetStep": 9,
  "lod": "coarse",                  // coarse | medium | fine (default coarse)
  "ops": [ /* §7.3 payloads, the same lowering as ExecutePlan, ascending stepIndex */ ] }
// stream: one event:"planStep" per executed step — the §7.2 shape, unchanged
// result
{ "planPreviewed": true,
  "snapshotId": 5012,                 // the HEAD echo; a preview has no snapshot
  "lastValidStep": 8,                 // null ⇒ the first executed step stopped
  "stoppedReason": "completed",       // completed | opFailed | needsRepair
  "perStepResults": [ … ],            // exactly the §7.2 PlanPrepared rules
  "bodies": ["body_…", …],            // the full candidate body set at lastValidStep, sorted
  "meshes": [ { "bodyId": "body_…", "bin": "mesh:body_…", "lod": "coarse", … } ] }  // §7.6 handles
```

- **Replay.** The ops run against an empty base, exactly as a from-0
  `ExecutePlan` (D5), with the same input resolution, NeedsRepair and
  stop-at-first-failure rules and the same `editedFrom` reading. The `planStep`
  stream is byte-shaped like §7.2, so a reader parses it with the same code.
  Steps run at the **Tier A** validation tier (`PreviewOp`'s), so the documented
  Tier A/B divergence above applies: geometry and signatures are unaffected, only
  a Tier B-only refusal can differ at commit. `checkpointFallbackReplay` is never
  read (the replay is an ordinary from-0 one); a commit that took the F12
  fallback may therefore resolve a §10 tie differently — a recorded residual.
- **Invisible to fencing.** After ANY terminal — ok, error, cancelled — the head
  bodies, partition, `historyPrefixHash`, `snapshotId`, `documentRevision`,
  `workerEpoch`, `hasScratch` and `hasRestoredBase` are unchanged, and a crash
  mid-replay strands no session slot (restart + head replay is the §8 crash
  path). A held prepared scratch and a parked restored base are untouched:
  the verb never uses the `fence_and_clone` path, never reserves a snapshot id
  and never claims the scratch or restored-base slot.
- **Fence.** `workerEpoch` and `expectedSnapshotId` are both REQUIRED and both
  compared with the head; a mismatch is `STALE_PREVIEW` with
  `detail = { requested, head, workerEpoch }`. A malformed or missing one, a
  non-array `ops`, an unknown `lod`, or ANY `baseCheckpoint` key is
  `PROTOCOL_ERROR`. `documentRevision`, `expectedBaseHash`, `artifacts` and
  `checkpointFallbackReplay` are not read.
- **Mesh scope.** A body in `bodies` gets a mesh iff it is absent from the head or
  its geometry differs from the head body with the same id (the worker compares
  the triangle-free B-rep plus health and face colours, under the snapshot fence
  above). A body in `bodies` with no mesh displays exactly as the head body; a
  head body absent from `bodies` does not exist in the candidate. Meshes obey the
  `PreviewOp` budget: every blob must fit `chunkSize` and, in aggregate,
  `initialBulkCredit`. An over-budget blob is retried at the next coarser tier
  (fine → medium → coarse) and the handle names the tier of the attempt that was
  sent. The retry is best-effort only: a coarser tier helps only when the shared
  tessellator re-triangulates the body, which this verb does not guarantee, so a
  client MUST treat `PREVIEW_MESH_BUDGET_EXCEEDED` as a possible outcome of ANY
  over-budget body and MUST NOT rely on a degraded success.
- **Mesh failures** are `UNSUPPORTED` (a closed §8 code) with
  `detail.diagnostics[0].reasonCode` `PREVIEW_MESH_BUDGET_EXCEEDED`
  (`evidence: {bodyId, bytes, limit}`) when the last tier tried does not fit, or
  `PREVIEW_TESSELLATE_FAILED` (`evidence: {bodyId}`) when triangulation fails.
- **Cancel.** A `cancel` frame ends the job with `CANCELLED`; the token is polled
  per step, inside the cooperative op paths, per meshed body and before the
  terminal.
- **Lane.** Kernel lane, single-writer with `ExecutePlan`. A replay holds the lane
  for the length of the plan, so the wedge deadline is `ExecutePlan`'s (§8).

##### Read-only edit operand context

Workers advertising `editOperandContext` additionally accept optional
`PreviewPlan.args.editOperandContext`: one fully lowered feature operation
(`opId`, `opType`, `inputs`, `params`). Rust supplies the authoritative effective
prefix strictly before that feature. The queried `opId` MUST NOT appear in
`ops`. This mode never executes the queried operation, prepares a document
change, publishes, mints persistent document identity, or produces meshes.
Its snapshot/epoch fences, streamed prefix steps, cancellation and crash
supervision are identical to ordinary `PreviewPlan`. The original feature and
its downstream operations are excluded. `editedFrom` is omitted.

The query contains at most **64 input refs**, including body refs. Both clients
and workers reject a larger query before replay; no truncation is permitted.
The numeric edit/commit contract is unchanged for larger operations. This is a
new context-query cap, not a limit on normal operation inputs.

The response retains `planPreviewed`, `snapshotId`, the complete prefix body set
and per-step results; `meshes` is empty. Additional `editOperandContext` contains:

- `eligibleBodies`: unique visible, healthy modeling bodies present in prefix
  scratch, excluding the edited feature's new output and every downstream body.
- `inputs`: exactly one entry per queried input, in request order. Every entry
  echoes `inputIndex`, `bodyId`, `elementId`, `kind`. A resolved face/edge entry
  provides finite `point`, unit `direction`, optional unit `tangent`, and
  `classification` using the existing `ClassifyElement` analytic frame vocabulary.
  A resolved body entry instead provides `bounds: {min: [x,y,z], max: [x,y,z]}`:
  finite, ordered B-rep bounds, with no fabricated point, direction or analytic
  classification. UI derives centers and corners from these prefix bounds.
  An unsupported, absent or ambiguous operand provides a nonempty `refusal` reason.

Resolution uses the same target-ownership checks, tracked binding and descriptor
ladder as operation execution, against private prefix scratch. Any identity
materialized while resolving the query exists only in that discarded scratch.
Faces are sampled inside their trimmed analytic domain with body orientation;
edge directions use local adjacent-face evidence. No final-head query, ordinal
fallback, body-center substitution or normalization of a cancelled whole-face
normal sum is allowed. Cylinder frames retain axis, radius and measured
material-side `sidedness` (`pin`/`hole`).

Callers verify complete prefix execution, exact input order/identity, bounded
cardinality, finite geometry and the full document/runtime/head fence before
exposing context. Missing capability means context unavailable, while the
existing unsupported-preview Apply fallback remains unchanged. A separate
latest-only read task per runtime is cancelled on replacement, publication,
restart or edit-session abandonment; scalar draft previews do not replace it.

#### Tessellate
Produces MESH1 meshes; large meshes stream on the bulk lane
([§5.2](#52-chunked-bulk-streams)). `mesh_format.md` defines MESH1.

```json
// req.args
{ "bodyIds": "all", "lod": "coarse", "includeEdges": true,
  "snapshotId": 5012 }                       // OPTIONAL (WP-H) — fence against the head
       // bodyIds: "all" | ["body_1","body_3"];  lod: "coarse"|"medium"|"fine"
// result
{ "meshes": [
    { "bodyId": "body_1", "streamId": 700, "format": "MESH1",
      "totalBytes": 4194304, "sha256": "…", "snapshotId": 5012 }
] }
```

Meshes label faces/edges with snapshot-scoped TopoKeys (`"f:22"`) and persistent
`ElementId`s where already minted. Meshing parallelism never affects IDs
(Invariant 5).

`Tessellate` returns `OP_FAILED` with `detail.bodyId` when OCCT meshing fails or
any nondegenerate face lacks a usable triangulation. A failed batch carries no
mesh handles or binary tail, including meshes already prepared for earlier
bodies in the batch. Consumers retain their last valid scene publication.
Faces bounded exclusively by degenerate edges may retain zero-triangle topology
rows; empty or surfaceless nondegenerate faces may not be silently omitted.
The same failure in an optional ExecutePlan tessellation artifact follows the
existing `ARTIFACT_TESSELLATE_FAILED` warning path and drops the entire artifact.

- **Capability gates.** Before sending, Rust applies the same per-op gates as
  `ExecutePlan` (`constraint.tangentAtPoint`, `op.boolean.tools`).
- **`snapshotId` (OPTIONAL, kernel-hardening WP-H, 2026-09-05)** — on
  `Tessellate` and on the §7.8 writers `ExportGeometry`, `ExportStep`,
  `ExportStl`, `ExportObj`. Absent ⇒ the live head, byte-identical to every
  pre-WP-H request. Present and ≠ the head's `snapshotId` ⇒ `STALE_PREVIEW`
  (§8; head untouched, NOTHING written — a stale export never leaves a file).
  Rust's mesh cache sends the `snapshotId` it is meshing FOR; on `STALE_PREVIEW`
  it re-reads the head once (`GetWorkerHead`) and re-issues, and never blanks
  the cache on a stale answer. That re-issue is for `Tessellate` ONLY (a mesh is
  a liveness artifact of whatever the head is). The re-issued answer belongs to
  the FRESH head and the transport reports that snapshot with the bytes. A
  consumer that stores or exports a mesh under a fixed snapshot identity (the
  mesh cache keyed by the published head, 3MF export whose face colours were
  resolved against one snapshot, component replay) MUST compare the two and
  refuse a mismatch as `stalePreview`; it never relabels the fresh bytes. The four WRITERS are never
  re-issued: a stale answer is surfaced as `stalePreview` and the caller decides
  — a bake or an export of a head that moved under the caller is geometry the
  caller never validated (`ExportStep`'s `faceColors` are even keyed by
  snapshot-scoped TopoKeys), so it is refused, not silently written. A present
  but MALFORMED `snapshotId` (not an unsigned integer) is `PROTOCOL_ERROR`
  (malformed args), never a silent unfenced write. `QueryMassProperties` and `ClassifyElement` stay
  unfenced live queries by recorded design (§7.5).

#### GetBodies
Returns BREP blobs (OCCT `BinTools`) for the given bodies; streams on bulk lane.

```json
// req.args
{ "bodyIds": ["body_1"], "snapshotId": 5012 }
// result
{ "bodies": [ { "bodyId": "body_1", "streamId": 701, "format": "BREP",
  "brepContentHash": "…", "totalBytes": 91234, "sha256": "…" } ] }
```

#### LoadBodies
Loads BREP blobs into the session (input via request `bin`/stream).

```json
// req.args
{ "bodies": [ { "bodyId": "body_1", "bin": "brep:body_1", "brepContentHash": "…" } ] }
// bin: [ { "name": "brep:body_1", "off": 0, "len": 91234 } ]
// result
{ "loaded": ["body_1"], "snapshotId": 5014 }
```

#### ProjectFaceBoundary
**Read-only kernel query.** Resolves a picked planar face within the current head
and returns its exact plane frame plus its boundary — and, in `coplanarBody`
scope, the boundary of every OTHER face of the same body coplanar with the
supplied plane — as 2D points and Line/Circle/Arc entities in that plane's UV.

It does **not** fence, prepare, accept, discard, or mint. Like the
[§7.5](#75-element-identity) identity verbs it reads a copy of the head, so a
stale or absent reference is `present:false` — an **answer, not an error**.

```json
// req.args
{ "snapshotId": 5012,
  "bodyId": "body_3", "topoKey": "f:22",   // or { "elementId": "el_…4a1" }
  "frameOnly": false,
  "plane": { "origin": [0,0,30], "xAxis": [1,0,0], "yAxis": [0,1,0], "normal": [0,0,1] },
  "scope": "coplanarBody",                 // "faceOnly" | "coplanarBody" (default)
  "options": { "pointMergeTolerance": 1e-5, "normalDotTolerance": 0.9999,
               "planeDistanceTolerance": 1e-3, "fallbackSegmentsPerCurve": 24 } }
// result
{ "present": true,
  "exact": { "origin": [0,0,30], "normal": [0,0,1], "anchor": [40,25,30] },
  "hasClosedBoundary": true,
  "faceCount": 2,
  "points": [ { "ref": "p0", "at": [0,0] }, { "ref": "p1", "at": [80,0] } ],
  "entities": [
    { "type": "Line",   "p0Ref": "p0", "p1Ref": "p1" },
    { "type": "Circle", "centerRef": "p4", "radius": 10 },
    { "type": "Arc",    "centerRef": "p5", "radius": 10,
      "startAngle": 0, "endAngle": 1.5707963267948966, "ccw": true }
  ] }
```

**Addressing.** `elementId`, else `{bodyId, topoKey}`. The `elementId` form carries
one rung more than [`QueryElement`](#queryelement): partition entry →
`(bodyId, topoKey)` → the body's sub-shape. `QueryElement`'s `elementId` branch
answers from the partition descriptor and never reaches a shape; this verb MUST
resolve all the way to a real face. A miss anywhere on that chain — unknown
`elementId`, missing body, stale `topoKey` — is `{ "present": false }` with
`ok:true`. A reference that resolves to a non-face element is `OP_FAILED`.
`snapshotId` is **advisory** here, exactly as in [§7.5](#75-element-identity):
the query always answers against the current head, and a `topoKey` minted under an
older snapshot simply fails to resolve (`present:false`). It is NOT a fence —
callers needing a stale-head guard must compare the head themselves.

**`frameOnly`.** When `true`, `plane` and `scope` are IGNORED and the result is
`present` + `exact` only. This is the first half of the plane handshake: the
caller has no basis yet, takes the kernel-exact frame, builds one, and sends it
back on a second call.

**`exact` is ALWAYS returned when `present`** (both modes): the kernel `gp_Pln`
origin and the **orientation-corrected unit normal** of the **seed** face
(reversed for a `TopAbs_REVERSED` face, so it points out of the solid). It lies ON
the face plane — a descriptor `center` does not, being an axis-aligned bbox
centre, which for a tilted face sits off-plane and would extrude a sliver.
Outside `frameOnly` it is an echo the caller SHOULD compare against the plane it
supplied (a tripwire, not a fence).

**`exact.anchor` (OPTIONAL, ADDITIVE, UX-2026-09-14 WP-1b)** is a point of the seed
face that the kernel CLASSIFIED `IN` or `ON` it at `BRep_Tool::Tolerance(face)`.
The worker tries, in order, the element descriptor's centre, the point of the face
nearest the plane location, and the face's surface centre of mass; it OMITS the key
when none classifies (an annulus every candidate falls into the hole of). Present
in both modes, and deterministic like everything else here.

`anchor` is on the face; `origin` is on the face's PLANE, which is not the same
claim. The `gp_Pln` location is a property of the surface, not of the boundary, and
for an imported body it routinely lies far outside the face it came from. A caller
freezing a resolution-ladder [§10](#10-resolution-ladder) anchor MUST freeze
`anchor`: an anchor off its own face contributes 0 to the `anchor` feature, so a
correct and unambiguous reference scores below the auto-bind gate — and re-picking
the same face freezes the same miss again. A caller building a sketch BASIS still
uses `origin` (that is the kernel-exact frame the boundary is expressed in).

**The `plane` argument is authoritative.** Every `at` and every arc/circle centre
is expressed in ITS UV; the worker MUST NOT substitute a basis of its own, even
when its own frame looks better. `plane` is REQUIRED unless `frameOnly:true`;
absent, it is `PROTOCOL_ERROR`. Units are **mm**; angles are **radians, CCW from
the plane's +X (U) axis**.

**Point refs are response-local.** `p<N>` is 0-based and indexes `points[]` of
THIS response only. They are not `ElementId`s, carry no persistence, and are not
comparable across responses. Every `p0Ref`/`p1Ref`/`centerRef` MUST resolve within
the same response's `points[]`. Points within `pointMergeTolerance` of each other
merge onto one entry, so **a ref reused across entities IS the same point** — that
is how adjacent boundary curves share an endpoint.

**Exactness.** A `GeomAbs_Line` edge stays a Line; a full circular edge stays a
Circle; a circular arc stays an Arc. An Arc's `startAngle`/`endAngle` are always
the CCW-ordered pair (sweeping from `startAngle` counter-clockwise reaches
`endAngle`); `ccw` reports the direction of the UNDERLYING kernel curve. Every
other curve type (B-spline, ellipse, …) falls back to a **Line polyline** of
`fallbackSegmentsPerCurve` segments. That fallback is **lossy** and permanent —
the emitted geometry no longer follows the true curve, and nothing downstream can
recover it.

**A non-planar SEED face is refused** with a recoverable `OP_FAILED`, in both
modes. It is never approximated.

**`scope: "coplanarBody"`** adds the edges of every OTHER face of the SAME body
coplanar with the **supplied** plane (tested against that plane, not the seed
face): `|n·n'| ≥ normalDotTolerance` and `|n·(p'−p)| ≤ planeDistanceTolerance` mm,
over ALL faces of the body — **not** an edge-adjacency walk, so DISCONNECTED
coplanar faces are included. Edges are deduped by `IsSame`, so a `TopoDS_Edge`
shared by two coplanar faces is emitted **ONCE**; an interior edge that survives
that way is intentional — it splits the projected profile into two regions, which
is faithful to the body's topology. `faceCount` reports how many faces were
walked (always `1` for `faceOnly`).

**`hasClosedBoundary`** is true when some wire closed: either it contributed a
full Circle, or it emitted ≥3 curves AND (the wire carries OCCT's closed flag OR
the walk's first and last points merged onto the same entry).

**Determinism.** For the same inputs against the same snapshot the response is
byte-identical across fresh worker processes. The emission order is normative:

1. the **seed** face first, then the remaining coplanar faces in
   `TopExp_Explorer(shape, TopAbs_FACE)` order;
2. within a face, its **outer** wire first, then its holes in
   `TopExp_Explorer(face, TopAbs_WIRE)` order;
3. within a wire, edges in `BRepTools_WireExplorer` order;
4. `entities[]` in that walk order, and `points[]` numbered by **first use**.

**Lane.** Kernel lane, alongside `ExecutePlan`/`PreviewOp`. It takes no locks
beyond the brief head copy, so it does not block an in-flight regen.

#### ProjectToSketchPlane

**Read-only, snapshot-FENCED kernel query.** Projects picked body edges (or a
picked face's whole boundary) into a supplied sketch plane's UV and returns them
as `Point`/`Line`/`Circle`/`Arc`/`Ellipse` entities, each carrying the source it
came from and a hash of its projected geometry. Added 2026-09-02.

It mints nothing, prepares nothing, and touches no head. Unlike its model
[`ProjectFaceBoundary`](#projectfaceboundary) it **IS snapshot-fenced**: a stale
`snapshotId` is `STALE_PREVIEW` ([§8](#8-error-taxonomy)), by the same rule
[`PrepareOffsetFace`](#prepareoffsetface) follows — the answer is committed into
a document sketch, and the `projectedHash` it mints becomes the baseline every
later staleness check compares against. An advisory read would let a stale
capture write a baseline that can never afterwards be detected as wrong.

```json
// req.args
{ "snapshotId": 5012,
  "sketchId": "sk_1",
  "plane": { "origin": [0,0,20], "xAxis": [1,0,0], "yAxis": [0,1,0], "normal": [0,0,1] },
  "mode": "edges",                          // "edges" | "faceOutline"
  "sources": [ { "bodyId": "body_3", "elementId": "el_…4a1", "kind": "edge" },
               { "bodyId": "body_3", "topoKey": "e:41",      "kind": "edge" } ],
  "options": { "pointMergeTolerance": 1e-5, "radiusTolerance": 1e-5 } }
// result
{ "snapshotId": 5012,
  "sketchId": "sk_1",
  "points":   [ { "ref": "p0", "at": [0,0] }, { "ref": "p1", "at": [20,0] } ],
  "entities": [ { "type": "Line", "p0Ref": "p0", "p1Ref": "p1",
                  "sourceRef": { "bodyId": "body_3", "elementId": "el_…4a1", "topoKey": "" },
                  "projectedHash": "9f2c4d1e77a0b355" } ],
  "refusals": [ { "bodyId": "body_3", "elementId": "el_…9c", "topoKey": "",
                  "code": "trimmedTiltedArc", "message": "…" } ] }
```

**`plane` is authoritative and `sketchId` is an ECHO.** Every `at`, centre and
angle is expressed in the supplied plane's UV; the worker MUST NOT substitute a
basis of its own, and MUST NOT resolve `sketchId` against its solver-lane sketch
store to obtain one (that copy can lag the document). `plane` is REQUIRED;
absent, it is `PROTOCOL_ERROR`. Units mm; angles radians CCW from +U.

**Addressing** is per source: `elementId`, else `{bodyId, topoKey}`, resolving all
the way to a real sub-shape exactly as `ProjectFaceBoundary` does. `kind` ∈
`edge` | `face` and is CHECKED, not trusted. `sourceRef` and every `refusals[]`
entry echo the address AS SENT — all three keys always present, empty string for
the rung that was not used — so a reader parses one shape and can tie either back
to the pick it sent.

**`mode`.** `edges` projects each source edge. `faceOutline` projects every
boundary edge of each source face — outer wire first, then holes, in
`TopExp_Explorer(face, TopAbs_WIRE)` order. For a face COPLANAR with the supplied
plane, `faceOutline` MUST produce the identical `entities[]` and point numbering
`ProjectFaceBoundary` `scope:"faceOnly"` produces for the same face and plane; a
divergence is a defect in this verb, not a licensed difference. The two projectors
share one point-merge rule, one wire order and one plane-parallel circle branch,
and the equality is ASSERTED rather than assumed — the canonical fixture runs both
verbs over the same face in one file, and `test_edge_projector` compares the two
buffers point for point. It binds wherever both verbs answer at all:
`ProjectFaceBoundary` TESSELLATES a curve type it cannot represent exactly, this
verb refuses it by name (below), so the equality covers exactly the faces whose
boundary is Lines and exactly-representable circular edges — which is every planar
face this stack builds.

**Point refs are response-local**, `p<N>`, 0-based, indexing THIS response's
`points[]` — the `ProjectFaceBoundary` rule verbatim, including the merge: points
within `pointMergeTolerance` collapse onto one entry, so **a ref reused across
entities IS the same point**. That merge is what lets a projected outline close
into a region. It is response-scoped and spans SOURCES, so two picked edges that
share a vertex share a point and the pair closes.

**Curve rules.** `n_c` is the source curve's plane normal, `n_s` the supplied
plane's normal. Both thresholds are RADIUS-RELATIVE, so the Line branch is the
exact continuous limit of the Ellipse branch:

* `GeomAbs_Line` → a `Line` between the projected endpoints.
* `GeomAbs_Circle`, plane-parallel (`r·(1 − |n_c·n_s|) ≤ radiusTolerance`) →
  `Circle` when closed, `Arc` when trimmed. An `Arc`'s `startAngle`/`endAngle`
  are the CCW-ordered pair and `ccw` reports the underlying kernel curve, exactly
  as in `ProjectFaceBoundary`.
* `GeomAbs_Circle`, edge-on (`r·|n_c·n_s| ≤ pointMergeTolerance`) → a `Line`. For
  a CLOSED edge it is the full chord: length `2r`, along `n_c × n_s`, centred on
  the projected centre — a sketch on a side face sees a hole as a line, and that
  is an answer, not a refusal. For a TRIMMED edge it is the chord between the two
  projected endpoints; a `2r` segment there would invent geometry the model does
  not have.
* `GeomAbs_Circle`, tilted and CLOSED → `Ellipse` with `majorR = r`,
  `minorR = r·|n_c·n_s|`, and `rotation` from the projected `n_c × n_s`
  direction, normalized per [§7.3](#73-op-payload-schemas-vertical-slice) and
  then FOLDED onto `(−π/2, π/2]`. The fold is required, not cosmetic: a major
  axis is a LINE, so `rotation` and `rotation ± π` are the same curve, while
  `n_c` and `−n_c` are the same circle — without it the sign of a source's axis,
  which is a fact about the model and not about the projected picture, would
  reach `projectedHash` and two identical projections could report different
  staleness.
* `GeomAbs_Circle`, tilted and TRIMMED → **refused** `trimmedTiltedArc`. The wire
  `Ellipse` has no angular extent (§7.3), so a partial tilted circle has no exact
  form. It is NOT approximated: emitting a full ellipse would BOUND A REGION the
  model does not contain, and a polyline is lossy and permanent (see
  `ProjectFaceBoundary`'s Exactness note).
* Every other curve type, `GeomAbs_Ellipse` INCLUDED → **refused**
  `unsupportedCurve`, naming the `GeomAbs` type. There is no polyline fallback on
  this verb.

**A projected `Ellipse` is held by `referenceLocked` alone.** Rust pins projected
POINTS with `Fixed`, and §7.4 forbids naming an ellipse ENTITY in any
curve-taking constraint, so an ellipse's `majorR`/`minorR`/`rotation` carry no
constraint — and, being unregistered with PlaneGCS, no solver pin either. Nothing
can move them, so this is sound; it is stated because the obvious "fix" (add a
`Radius`) is an unsupported-constraint failure. Note the §7.4 consequence: one
projected tilted circle introduces an `Ellipse` and its sketch then omits the
WHOLE `entityStates` map.

**Refusals are ANSWERS, per source** (`ok:true`), never whole-call errors:
`absent` (unknown `elementId`, stale `topoKey`, missing body — this verb has no
`present:false`, because a batch has no single presence answer), `kindMismatch`
(the declared `kind` is not the one `mode` projects, or the resolved shape type
contradicts it), `unsupportedCurve`, `trimmedTiltedArc`, `degenerate` (zero-length
edge, `r ≤ kPointEpsilon`, an edge that projects onto a single point),
`faceNotPlanar` (`faceOutline` on a non-planar face). One dead pick never voids
the other sources; `entities[]` and `refusals[]` are both populated. A refusal is
ATOMIC: a refused source contributes neither an entity nor a point, so `points[]`
numbering never records a source that produced nothing. Within `faceOutline` a
single degenerate boundary edge is SKIPPED rather than refused (as
`ProjectFaceBoundary` skips it), but any NAMED refusal fails the whole face —
half an outline does not close, and reference-locked geometry that merely LOOKS
like an outline is worse than a named refusal.

Only two conditions are whole-call errors, and neither grows the §8 taxonomy: a
stale `snapshotId` is `STALE_PREVIEW`, and a malformed request — absent or
degenerate `plane`, unknown `mode`, a `kind` outside `edge`/`face`, an empty or
over-cap `sources` — is `PROTOCOL_ERROR`.

**`projectedHash`** is FNV-1a 64-bit over the entity type token followed by that
type's shape scalars, each `llround(v / 1e-6)` as i64 little-endian — the
`quantizationVersion = 1` grid ([§10](#10-resolution-ladder)). Field order:
`Line` u0,v0,u1,v1 · `Circle` cu,cv,r · `Arc` cu,cv,r,startAngle,endAngle
(`ccw` NOT hashed) · `Ellipse` cu,cv,majorR,minorR,rotation post-normalization.
Coordinates are the MERGED `points[]` values, the ones the reader sees.
It covers the PROJECTED UV GEOMETRY ONLY — not `sourceRef`, not point refs, not
emission order, and nothing about the source in 3D. Two edges projecting onto the
same 2D curve hash identically, deliberately: the question is "did the picture in
this sketch change", not "did the model change", so a source that slides along
the sketch normal is NOT stale. The 1e-6 grid is also what makes the hash survive
the libm differences between macOS and Linux.

**Determinism.** Same head + same request ⇒ byte-identical response. Emission
order is normative: `sources[]` in REQUEST order; within a `faceOutline` face,
outer wire then holes; within a wire, `BRepTools_WireExplorer` order;
`points[]` numbered by first use; `refusals[]` in request order.

**Lane.** Kernel lane. Head copy only; no scratch, no snapshot, no minting, no
`bodyEvents`, no bin tail.

#### PrepareEdgeOp

Read-only, snapshot-fenced Fillet/Chamfer authoring handshake. OCCT contour
membership is execution authority; the worker first verifies the shared
`EdgeChainer` gives the same closure, then returns deterministic edge evidence.
It mints no ids. Rust batch-promotes the entire accepted response atomically;
partial promotion fails the arm before any id/cache mutation. A fresh closure
must receive a successful final exact `PreviewOp` response before commit; timeout
is refusal, not approval.

The JSON below is the worker result. The Tauri command promotes that exact batch
against the echoed `snapshotId` before returning it to the frontend and adds
`elementId`, `bodyId`, and `kind:"edge"` to every accepted `edges[]` entry. A
head change between preparation and promotion rejects the whole command.

```json
// req.args
{ "snapshotId": 5012,
  "mode": "Fillet",
  "pickedEdges": [ { "bodyId": "body_3", "topoKey": "e:4" } ],
  "chainTangentEdges": true }
// accepted result
{ "snapshotId": 5012,
  "targetBodyId": "body_3",
  "edges": [
    { "topoKey": "e:4", "picked": true,
      "anchor": { "worldPoint": [1.0, 2.0, 3.0] }, "descriptor": { },
      "contour": 0, "adjacentFaces": ["f:3", "f:6"] },
    { "topoKey": "e:5", "picked": false,
      "anchor": { "worldPoint": [2.0, 2.0, 3.0] }, "descriptor": { },
      "contour": 0, "adjacentFaces": ["f:5", "f:6"] }
  ],
  "refusal": null }
```

- Each pick uses exactly one address: `{bodyId,topoKey}` or `{elementId}`.
- **`contour` + `adjacentFaces` (additive, kernel-hardening WP-F, 2026-09-03; on
  every accepted `edges[]` entry).** `contour` is the 0-based index of the tangent
  contour the edge belongs to: contour `k` is the one seeded by the `k`-th smallest
  PICKED edge ordinal on THIS snapshot that no earlier contour already covers (picks
  are sorted and de-duplicated before the closure analysis, and a pick already inside
  a previous contour's closure adds no new index). It is ordinal-derived and therefore NOT stable across an
  edit — a client MUST NOT persist it; a Chamfer's `referenceFaces` are keyed by
  `edgeId`, never by contour index (one pair per distinct `contour` value at
  authoring time). `adjacentFaces` is the edge's adjacent faces on this snapshot as
  TopoKeys, sorted by face ordinal ASCENDING and de-duplicated by `IsSame` — one
  entry for a seam edge (its lateral face is adjacent on both sides), NONE for a
  free edge, two for a manifold edge, every adjacent face (ascending) for a
  non-manifold edge. The frontend promotes ONE entry of ONE edge per
  contour through [`AcquireElementIds`](#acquireelementids) to author a Chamfer
  `referenceFaces` pair; `adjacentFaces[0]` of a contour's first listed edge is the
  legacy smaller-ordinal face, so a default pick moves nothing. Rust forwards both
  fields to the frontend verbatim (`contour` unsigned, `adjacentFaces` an array of
  strings — a malformed entry fails the parse like any structural field).
- Refusals are successful answers with empty closure: `crossBody`,
  `unsupportedEdge`, or `chainMismatch`; they carry `{code,message,edges}`.
- Missing/stale `snapshotId` refuses; identical head + request gives a
  byte-identical ordinal-ordered response.

#### AnalyzeEdgeOpRange

What radii (or chamfer distances) will this edge selection ACTUALLY take?
Read-only, snapshot-fenced, and — unlike every other verb in §7.5/§7.6 — it runs
real geometry: one probe is one `FilletBuilder` (or one equal-leg
`BRepFilletAPI_MakeChamfer`) at one value, classified by the same **authoritative
publication tier** a commit uses, never the TierA preview downgrade — and, since
kernel-hardening WP-G (2026-09-06), by the remnant floor: a probe that passes
the tier but leaves a sub-resolution face or edge is a non-success (see the
result block below). Nothing is extrapolated and no formula is applied; every
number below is backed by a build that ran. Added 2026-08-20.

It mints nothing, creates no scratch, publishes no snapshot, emits no
`bodyEvents` and carries no bin tail. `GetWorkerHead` is identical before and
after (fixture-asserted). The closure it analyses is the SAME closure
[`PrepareEdgeOp`](#prepareedgeop) freezes, computed by the same call — a bound
measured on a different edge set than the one the commit uses would be worse than
no bound at all.

```json
// req.args
{ "snapshotId": 5012,               // REQUIRED, FENCED — stale ⇒ STALE_PREVIEW
  "mode": "Fillet",                 // Fillet | Chamfer (EQUAL-LEG only — see below)
  "pickedEdges": [ { "bodyId": "body_3", "topoKey": "e:4" } ],  // or { "elementId": … }
  "chainTangentEdges": true,
  "range": { "min": 0.001, "max": 12.0 },   // optional mm window; clamped
  "probeBudget": 96 }                       // optional; clamped to [8, 128]
// result
{ "snapshotId": 5012,               // ECHO of the head it answered against
  "mode": "Fillet",
  "targetBodyId": "body_3",
  "edges": [ "e:4" ],               // ordinal-ordered TopoKeys of the analysed closure
  "searchedRange": { "min": 0.001, "max": 17.32 },
  "lowerBound": 0.001,              // SMALLEST proven-feasible value, or null
  "bestKnownMax": 9.9985,           // LARGEST proven-feasible value, or null (WP-G: the remnant floor
                                    //   moved the 10 mm box from 9.99925 to 9.9985 — see below)
  "provenUpperBound": 9.99925,      // smallest proven-INfeasible value ABOVE bestKnownMax, or null
  "feasibleIntervals": [ { "lower": 0.001, "upper": 9.9985 } ],
  "intervalsTruncated": false,
  "limitingEntities": [ { "topoKey": "e:4", "kind": "edge" } ],
  "confidence": "bracketed",
  "monotonicObserved": true,
  "probesUsed": 71,
  "budgetExhausted": false,
  "stoppedReason": "converged",     // converged | budgetExhausted | deadline
  "refusal": null,
  "remnantFloorHit": true,          // OPTIONAL (WP-G, 2026-09-06): some probe BUILT but left a face
  "remnantFloorMeasure": {          //   below res² or an edge below res (1e-3 mm) and was
    "kind": "edge",                 //   classified a non-success; absent ⇒ no probe did
    "value": 7.5e-4, "radius": 9.99925 } }
```

- **Remnant floor (kernel-hardening WP-G, 2026-09-06).** A probe whose result
  BUILDS and passes the publication tier but carries a face of area below
  `res²` or an edge shorter than `res` (the 1e-3 mm authoring resolution) is a
  NON-success — it never advances `bestKnownMax`, never joins a
  `feasibleInterval`, and is the `provenUpperBound` candidate the rule below
  already names, so every invariant here holds unchanged; the two optional
  fields above report it. Such a probe's `limitingEntities` contribution is the
  requested closure (the same `edges[]`), since the remnant is a consequence of
  the whole contour, not of one entity (finding fillet-chamfer-2: the clamp used
  to steer onto 0.5 µm remnant faces Tier B does not catch). The scan covers
  ONLY the faces the probe GENERATED or MODIFIED and their edges — a
  sub-resolution edge that already existed in the input (an imported sliver, a
  near-coincident boolean's leftover) is the input's property and never makes a
  probe a non-success. The remnant probe's `limitingEvidence.diagnosticCode` is
  `FILLET_REMNANT_FLOOR` (`CHAMFER_REMNANT_FLOOR` in Chamfer mode), catalogued
  beside `FILLET_PROBE_THREW`. The two result fields stop at the wire for now —
  `EdgeOpRangeDto` does not carry them and no consumer reads them; a later
  entry adds them when a consumer exists. The `analyze_edge_op_range.ndjson`
  fixture pins both on the 10 mm box (the remnant is an edge, `$any` measure).

**The normative invariant.** `lowerBound ≤ bestKnownMax < provenUpperBound`
whenever all three are non-null.

**`mode: "Chamfer"` is an EQUAL-LEG oracle, normatively.** Every probe it runs is
`Add(v, v, edge, refFace)`. A consumer MUST NOT apply the returned bound to a
chamfer carrying [`angleDeg`](#73-op-payload-schemas-vertical-slice) or
`distance2`: those build a different solid, so the frontier this verb measured
says nothing about theirs. There is no partial credit here — the bound is not
"approximately right" for an asymmetric chamfer, it is a measurement of another
shape. In those two modes the frontend drops to UNCLAMPED input and lets the
commit refuse, exactly as it did before this verb existed.

- `provenUpperBound` is the smallest infeasible probe **above `bestKnownMax`**,
  NOT the smallest refusal overall. With an island present those are different
  values, and the smaller one bounds nothing — the kernel built something above
  it. `null` means no probe above `bestKnownMax` refused.
- `feasibleIntervals` are ascending, disjoint, at most 8, and **both endpoints of
  every interval were actually probed and actually built**. An interval is never
  widened to the neighbouring refusal: the frontier between them was never
  observed. `intervalsTruncated:true` means the list overflowed; the FIRST and
  LAST intervals are then always kept — they carry `lowerBound` and
  `bestKnownMax`, and dropping either would hand a consumer a ceiling above a
  value the kernel proved — and the remaining ≤6 slots take the widest of the
  interior intervals. So `feasibleIntervals[0].lower == lowerBound` and
  `feasibleIntervals[last].upper == bestKnownMax` hold in every non-empty case,
  truncated or not.
- `limitingEntities` (≤8, snapshot-scoped) are taken from the diagnostics of the
  bounding refusal at `provenUpperBound`. **EMPTY when the kernel did not
  attribute the failure** — OCCT does not always name a contour, and inventing
  an attribution would be worse than none. Inferring one is forbidden.
- `searchedRange` echoes the effective window the answer covers: the request's
  `range` clamped into the kernel's own body-derived bracket, whose default is
  `[authoring_resolution() = 1e-3 mm, bounding-box diagonal]`. Nothing outside
  the window is reported. The upper seed is a deliberate OVER-estimate and is
  **not** a claim about feasibility — a near-flat dihedral can take a blend
  larger than the part.
- `probeBudget` caps the number of BUILDS. It is clamped into `[8, 128]`,
  defaulting to `96`: one probe measures 2.25 ms over the real success/refusal
  mix on a 10 mm box (Release, OCCT 8.0.1) and a complete search of that fixture
  takes 71 probes, so 96 is the smallest round cap above a full search and 128
  bounds a worst case near half a second. Below 8 the staged search cannot finish
  its growth ladder, so a smaller number buys a useless answer, not a cheaper one.
- `probesUsed` is DIAGNOSTIC and non-contractual — never assert it in a fixture
  except as zero on a refusal.

**`confidence` — a TOTAL decision tree, evaluated in this order.** Each rung
states what a consumer may do with the numbers.

| Rung | When | What a consumer may enforce |
|---|---|---|
| `none` | `lowerBound` is null (nothing built, or a refusal) | nothing — no clamp at all |
| `nonMonotonic` | `monotonicObserved:false` | the INTERVALS, not a single ceiling. Outranks truncation: an island is a fact about the geometry, a truncated search is a fact about the budget |
| `lowerOnly` | `provenUpperBound` is null | the FLOOR only — the ceiling is unproven |
| `coarse` | `budgetExhausted` or `stoppedReason:"deadline"` | a ceiling at `bestKnownMax`, **never** `provenUpperBound`: the search stopped early, so the real frontier may sit well below it |
| `bracketed` | otherwise | a hard ceiling — a complete monotonic search probed both sides of the frontier |

**Two stops, both normal.** A `probeBudget` exhaustion and the worker's wall
deadline (**1500 ms**, checked between probes) both end the search and return
`ok:true`; the answer is still true, just looser, and `stoppedReason` says which
ended it. Only a §3.5 `cancel` is an error (`CANCELLED`), and it carries **no
partial result**.

**Cancellation is not instant for Chamfer.** A fillet probe hands the cancel
token to `FilletBuilder`, so a long OCCT blend aborts mid-build.
`BRepFilletAPI_MakeChamfer` has no `UserBreak` hook, so a chamfer probe can only
be stopped BETWEEN builds — cancellation and the deadline both take effect there.
The residual exposure is exactly one uninterruptible chamfer build, which is the
same exposure the existing chamfer commit and preview paths already carry.

**Refusals are answers** (`ok:true`), never errors, and they run ZERO probes:
`crossBody`, `unsupportedEdge`, `chainMismatch`, carrying the same
`{code,message,edges}` shape as `PrepareEdgeOp`. A refusal reports every bound as
`null` — never `0.0`, which is a value a caller could act on — with
`confidence:"none"`, `probesUsed:0` and `searchedRange:{min:0,max:0}`, because
nothing was searched. `PROTOCOL_ERROR` (missing/unknown `mode`, absent
`pickedEdges`), `STALE_PREVIEW` (stale `snapshotId`) and `REF_UNRESOLVED` (a pick
that does not resolve) stay errors, exactly as in `PrepareEdgeOp`.

**A `Standard_Failure` escaping ONE probe classifies THAT VALUE infeasible and
the search continues.** It must never reach the Dispatcher's blanket
`OP_FAILED` catch — one bad value is a fact about that value, not a failure of
the analysis.

**Determinism.** Identical head + identical request ⇒ byte-identical response
for a `converged` or `budgetExhausted` stop: there is no randomness, the probe
SEQUENCE is fixed, and every probe value is produced by IEEE-754 `+ - * /` and
`sqrt` alone (no libm transcendental), so it is identical on macOS and Linux. A
`deadline` stop is **explicitly exempt** — it depends on machine load by
construction, which is the price of bounding an interactive call by wall time.

#### PrepareOffsetFace

Read-only OffsetFace authoring handshake — the first half of the
[`op.offsetFace`](#73-op-payload-schemas-vertical-slice) freeze. Given the
user's picked faces, it computes on a copy of the head: the G1 tangent-chain
closure (`BRepLib::ContinuityOfFaces ≥ G1` at `angleTol` ≈ 1e-4 rad, BFS over
2-manifold edges, output sorted by face ordinal), the Total opposite-face
candidate (fail-closed: full-footprint anti-parallel coverage + material-column
validation, exactly one passing candidate), and the current dimensions that seed
absolute distance types. Added 2026-08-06.

It does **not** fence, prepare, accept, discard, or — critically — **mint**:
the response carries snapshot-scoped TopoKeys + descriptor/anchor EVIDENCE only,
never `ElementId`s. Rust promotes the evidence through the snapshot-fenced
[`AcquireElementIds`](#acquireelementids) →
[`BindElementIds`](#bindelementids) transaction; the frontend then builds the
final persisted params and runs a final exact [`PreviewOp`](#previewop) with them
before commit. OffsetFace commits FAIL CLOSED on a missing/failed handshake
(op-specific strictness — the generic preview barrier's timeout-success is not
sufficient here).

```json
// req.args
{ "snapshotId": 5012,
  "pickedFaces": [ { "bodyId": "body_3", "topoKey": "f:22" },   // or { "elementId": "el_…4a1" }
                   { "elementId": "el_…9c" } ],
  "chainTangentFaces": true,
  "distanceType": "Offset" }        // Offset | Total | Radius | Diameter
// result
{ "snapshotId": 5012,               // ECHO of the head it answered against
  "targetBodyId": "body_3",
  "faces": [                        // FULL operative closure, stable face-ordinal order,
    {                               // picked ∪ tangent chain (picked flagged)
      "topoKey": "f:22", "picked": true,
      "anchor": { "worldPoint": [1.0, 2.0, 30.0], "surfaceUv": [0.5, 0.5] },
      "descriptor": { /* §10 evidence descriptor, verbatim */ } },
    { "topoKey": "f:23", "picked": false, "anchor": { … }, "descriptor": { … } }
  ],
  "oppositeFace": { "topoKey": "f:04", "anchor": { … }, "descriptor": { … } },  // Total only
  "currentDims": { "radius": 5.0, "thickness": 10.0 },  // keys present when measurable
  "refusal": null }                 // or { "code", "message", "faces": ["f:31"] }
```

- **Refusals are answers, not errors** (`ok:true`): `crossBody` (picks span
  bodies), `unsupportedSurface` (non-planar/non-cylindrical in the closure,
  naming the faces), `chainMismatch` (`chainTangentFaces:false` but the closure
  exceeds the picks — the kernel auto-propagates across tangent junctions and
  cannot hold them fixed, spike-characterized), `noUniqueOpposite` /
  `notPlanar` / `chainOnTotal` (Total constraints), `notCylindrical` /
  `mixedAxis` (Radius/Diameter coaxial-set constraints), `nonManifold`.
- A stale `snapshotId` MUST be refused with `STALE_PREVIEW` semantics (compare
  [AcquireElementIds](#acquireelementids) `REF_UNRESOLVED`): the closure is
  about to be FROZEN into a document record, so unlike the advisory §7.5 reads
  this verb IS snapshot-fenced.
- Determinism: identical head + identical request ⇒ byte-identical response
  (ordinal ordering everywhere, no pointer/hash iteration).

### 7.7 Checkpoints

#### SaveCheckpoint
Emits an **atomic artifact set** for a step: BREP blobs (BinTools) + ElementMap
partition JSON + the 3 signatures + `historyPrefixHash`, each wrapped in a
Rust-readable envelope. Blobs stream on the bulk lane.

```json
// req.args
{ "stepIndex": 4, "retainSteps": [1, 3] }   // retainSteps optional
// result
{
  "checkpointId": "ckpt_9",
  "stepIndex": 4,
  "historyPrefixHash": "9c4d…",
  "artifacts": [
    {
      "bodyId": "body_3",
      "bin": "ckpt:body:body_3",
      "codec": "brep-bintools",
      "envelope": {
        "artifactSchemaVersion": 1,
        "occtFingerprint": "9a1c33f0e7b24d10",
        "descriptorVersion": 1,
        "resolverVersion": 1,
        "quantizationVersion": 1,
        "solverPolicyVersion": 4,
        "signatureVersion": 1
      },
      "size": 91234,
      "contentHash": "bb22…"
    }
  ],
  "elementMapPartition": { "bin": "ckpt:partition", "format": "elementmap-json", "size": 2048, "sha256": "…" },
  "signatures": { "geometry": "…", "bodyLifecycle": "…", "referencedBinding": "…" }
}
```

- `retainSteps` (optional array of unsigned step indices): every earlier checkpoint
  Rust still offers to its planner. After storing `stepIndex` the worker erases each
  retained step that is neither listed nor `stepIndex` itself. A listed step the
  worker does not hold is ignored; `[]` keeps only `stepIndex`. Rust always sends the
  list as it stood BEFORE this save, so a save whose artifacts Rust then discards
  (an edit overtook it) has erased nothing Rust still offers. A save the worker serves
  only after a newer one can erase that newer step; its restore then answers
  `restored:false`, which costs a replay and nothing else.
- **Hard cap.** The worker never holds more than **8** checkpoints. Above it the least
  recently saved step goes first, listed or not; the step just saved never goes. The
  cap exists for a caller that sends no list and MUST stay above Rust's ladder width
  plus one (5 + 1), so it never erases a step a listing Rust still offers.
- **A replayed import.** Accepting a plan that holds an `ImportStep` op also erases every
  checkpoint at or above the plan's lowest `stepIndex`. Each reading of an import makes
  its own source face claims, and a third set beside the head and the next replay could
  exhaust their process-wide budget: references that carry `importSourceIdentity` would
  need repair. Rust drops the same steps when it adopts the plan, so it offers none of them.
- **Compatibility.** Absent, or malformed as a whole or in any element (§4), means "no
  list": only the cap applies. An older Rust therefore stays bounded, and may be
  answered `restored:false` for a step it still offers. An older worker ignores the
  field and keeps every step until the session closes, as before.
- **A checkpoint is the replay of its steps.** OCCT writes into the shapes it is
  given, so a checkpoint never shares shapes with a head that is being read or with a
  plan built on it. When a preview or a range probe has already written into the head,
  SaveCheckpoint answers `OP_FAILED`, erases as listed and keeps nothing for
  `stepIndex`; the next replay is saved again.
- **What eviction does not touch.** Neither the head nor the restored-base slot: the
  slot holds its own copy, so a base restored before its step was erased still serves
  the plan that names it. Restoring an erased step answers `restored:false` without
  drift and Rust replays from 0. That replay keeps an `editedFrom > 0` claim, and a
  plan claiming `0` never starts from a checkpoint (§7.2), so an input not accepted
  stays refused whether or not the step was erased.

Each artifact carries outer `bodyId`, `bin` (the `ckpt:body:<bodyId>` binary
section name), `codec`, `size`, `contentHash`, plus an `envelope` containing
exactly the seven version/fingerprint axes shown above (Rust adds `step`,
`historyPrefixHash` and the B-rep content hash itself from the response). The
`envelope` member is REQUIRED on every `artifacts[]` entry: Rust refuses a
SaveCheckpoint artifact without it, or with any axis missing, a mismatching
fingerprint, or a `size` that differs from the binary section. Canonical
fixture: `restore_checkpoint_base.ndjson` pins the envelope axes (worker
harness lane; the Rust parser's hard-fail is unit-tested in
`crates/onecad-app/src/worker/checkpoint_result.rs`, and the Rust fixture replay does not run this file). Rust reads the emitted axes, never stamps current versions onto old
bytes. Missing solver policy in legacy persisted envelopes means policy 1, never
the current policy 2. Retained C++ checkpoint metadata also checks solver policy
before installing a restored base. Persisted mesh cache manifests record solver
policy; missing or incompatible policy discards only disposable caches and
replays authoritative JSON. The app requires a policy-2 worker handshake in both
debug and release. Other additive result members remain tolerated when absent
(`envelope` itself is not one of them; the legacy "missing solver policy means
policy 1" rule above applies only to persisted envelopes read back from disk).
Fingerprint, kernel, quantization and all other policy axes remain unchanged.

Checkpoints are **disposable caches**: an envelope whose versions/fingerprint are
incompatible is discarded + replayed; a checkpoint never blocks opening the
authoritative JSON (Invariant 7).

#### Checkpoint lifetime — in-session only (V2 policy)

A checkpoint lives **only for the worker session that minted it**. `RestoreCheckpoint`
resolves `checkpointId` against the worker's in-session map, so a checkpoint that
outlives the worker process can only ever answer `restored:false`.

Normative consequences:

* The app **MUST NOT write** the container's `checkpoints/` cache section. The section
  and its `checkpoints/<step>.json` / `.bin` layout stay part of the container format —
  readers **MUST tolerate it present or absent** — but nothing produces it.
* A reader that finds `checkpoints/` entries (a legacy container) **MUST ignore them**
  and log once; the next save drops them and the container shrinks.
* Rust keeps a **bounded** in-session ladder and evicts every checkpoint at or above a
  mutated timeline step (those prefixes are hash-stale by definition). It names what is
  left in `SaveCheckpoint.retainSteps`, so the worker's map is bounded with it.
* Nothing above is a correctness dependency: with zero checkpoints every plan replays
  from 0 and produces the identical head (Invariant 7).

#### RestoreCheckpoint
Installs a checkpoint into the worker's **restored-base slot** (kernel-hardening
WP-H, 2026-09-05) for the `ExecutePlan` that names it in `baseCheckpoint`
(§7.2); verifies the envelope signature and reports drift. **The head is
untouched**: `snapshotId`, `historyPrefixHash` and the published bodies do not
change, so an unfenced reader between the restore and the plan still sees the
head, never the rolled-back state. `GetWorkerHead.hasRestoredBase` reports the
pending base. (Before WP-H the restore was installed into the live head and the
result's `snapshotId` was the NEW head; the field now echoes the UNCHANGED head
— the one deliberate result-semantics change of the entry.)

```json
// req.args
{ "checkpointId": "ckpt_9", "expectedHistoryPrefixHash": "9c4d…" }
// bin/streams: the artifact blobs Rust supplies back
// result
{ "restored": true, "snapshotId": 5012, "driftDetected": false,   // snapshotId = the UNCHANGED head
  "driftDetail": null }   // when driftDetected: { signature: "geometry"|"bodyLifecycle"|"referencedBinding", expected, actual }
```

### 7.8 IO

Paths are **Rust-provided temp paths** (the webview has zero fs capability; Rust
does all IO and handles hostile files in the isolated worker).

#### InspectStep

Read-only preflight probe — parses a STEP file WITHOUT mutating any session
state (addressed like the §7.5 identity verbs: no fence, no scratch, no
publish). The actual import is the §7.3 `ImportStep` **op**, executed inside
`ExecutePlan` like every other op. (The former `ImportStep` *verb* specified
here was removed 2026-08-02 before any implementation existed — a
session-mutating import verb is invisible to full-replay regen, which would
delete its bodies on the next regen; see the changelog.)

```json
// req.args
{ "path": "/tmp/onecad/import_ab12.step", "includeGeometry": true }
// result
{ "solidCount": 2, "sourceUnit": "INCH", "bbox": { "min": [0,0,0], "max": [50.8,25.4,12.7] },
  "productNames": ["Bracket", "Pin"], "geometryCodec": "xbf", "geometryFormat": 12,
  "diagnostics": [ { "severity": "warning", "code": "STEP_HEALED", "message": "…" } ] }
// bin (only when includeGeometry): { "name": "geometry", … } — the healed
// result serialized in `geometryCodec`, solids in the §7.3 ordinal order
```

- `includeGeometry` (default `false`): when `true`, the response's binary tail
  carries the **healed, mm-normalized, UNSCALED** result serialized in the
  worker's preferred replay codec, named by `geometryCodec` with its binary
  format version in `geometryFormat` (pinned into §7.3
  `ImportStep.brepFormat`). Current codec is `"xbf"` (BinXCAF — round-trips
  shapes + XCAF product names + face colors; plain BinTools `.brep` loses the
  attributes, which is why the lane moved off it; `"brep"` remains a valid
  §7.3 `sourceCodec` for documents that carry it). Rust probes once at
  import-command time, persists the geometry bytes alongside the STEP source,
  and authors the record against them — replay never re-parses STEP.
  (2026-08-02 later same day: `includeBrep`/`brepFormat`/bin `"brep"` renamed
  to the codec-neutral forms before any release shipped — no compat shim.)
- The probe honors cancel; a malformed file is an `OP_FAILED`-class error
  response (recoverable), never `PROTOCOL_ERROR`.

#### ExportGeometry

Bakes live bodies into one of the **§7.3 replay codecs** — the byte forms
`ImportStep.sourceCodec` reads back — at a Rust-provided temp path.

```json
// req.args
{ "path": "/tmp/onecad/bake_ef56.brep", "bodyIds": ["body_3"], "codec": "brep",
  "union": false, "snapshotId": 5012 }        // snapshotId OPTIONAL (WP-H, §7.6 Tessellate)
// result
{ "written": true, "bytes": 91234, "codec": "brep", "format": 4, "solidCount": 1 }
```

- The inverse of `InspectStep`'s conversion lane: that one converts a FOREIGN
  STEP file into the replay form, this one converts geometry ALREADY IN THE
  SESSION. It exists because a Component Library `embedded` / `document` source
  (spec §2.1) is a baked solid cached in the placing document, and "Save as
  Component" has to produce that solid from what the user modelled.
- `codec` ∈ `"brep"` | `"xbf"`, **required — there is no default**: the caller
  pins the value it will record as `sourceCodec`, so the worker must never
  silently pick a different byte form than the record claims. `xbf` additionally
  carries per-face colors (`brep` does not — the same asymmetry that moved the
  STEP conversion lane to `xbf`, see 2026-08-02 below).
- `format` echoes the binary format version actually written (BinTools `4` /
  OCAF `12`), so a record's `brepFormat` pin is never hardcoded Rust-side.
- A published body is SOLID-LIKE, not necessarily a bare `TopAbs_SOLID`
  (`single_solid_policy` admits a compound wrapper), so each body is flattened
  to the solids it contains and `solidCount` reports the total written. A body
  containing NO solid is a recoverable `OP_FAILED` naming the body — both replay
  readers reject a non-solid, and refusing here reports it where it can still be
  acted on rather than at the far end of a save/reopen.
- `xbf` carries face colors only for a body that flattens to exactly one solid
  (what a component is, spec §9). A multi-solid body's colors are indexed by the
  body's own face map and would need a `ModifiedShape` remap to re-index per
  solid; they are dropped rather than misapplied.
- `bodyIds` is **required and non-empty** (unlike `ExportStep`'s "all" default) —
  a bake is always about a chosen body, and "everything in the session" is never
  a meaningful component.
- `union` (optional, default `false`): when the addressed bodies flatten to more
  than one solid, fuse them (`BRepAlgoAPI_Fuse` chain) into ONE before writing.
  Opt-in because spec §9's one-solid rule is enforced Rust-side at save time, and
  the author is offered the fuse only after being told their body is not one
  solid — a bake that fused silently would change what they modelled. A fuse of
  DISJOINT solids "succeeds" in OCCT and returns a compound that still holds
  both, so the RESULT's solid count is checked as well as `IsDone()`; anything
  other than exactly one solid is a recoverable `OP_FAILED` (`"union refused —
  …"`) and nothing is written. `union` never affects a body that already
  flattens to one solid. Face colors are dropped for a fused result — a fuse
  rewrites the face set, and the source body's face indices no longer address
  anything (the same rule the multi-solid case above follows).

#### ExtractPrismProfile

**Snapshot-fenced prism analysis + canonical profile bake** — the worker half of
the component-library "vendor a STEP extrusion" ingest tool ([§7.3](#73-op-payload-schemas-vertical-slice)
`source.kind = "profile"`). Given a body it decides whether that body IS a prism,
and when it is, writes the canonical end-cap FACE to a Rust-provided temp path in
the `brep` replay codec — the exact byte form a `profile` source reads back.

It does not fence-and-clone, prepare, accept, discard, publish or **mint**: no
`bodyEvents`, no `elementMapDelta`, no scratch, no snapshot, no bin tail.
`GetWorkerHead` is byte-identical before and after (fixture-asserted).
"Read-only" here means read-only with respect to SESSION state; it writes a file,
exactly as the other §7.8 verbs do.

Its answer is FROZEN into a package, so — like `PrepareOffsetFace` and unlike the
advisory §7.5 reads — `snapshotId` is REQUIRED and FENCED: a value that is not
the current head snapshot is `STALE_PREVIEW`.

```json
// req.args
{ "snapshotId": 5012,
  "bodyId": "body_3",
  "path": "/tmp/onecad/profile_ab12.brep",   // optional; omit to analyse only
  "axisHint": [0, 0, 1] }                    // optional
// result — a prism
{ "prism": { "axis": [0, 0, 1],
             "endCap": { "topoKey": "f:6" },
             "lengthMm": 500.0,
             "areaMm2": 380.3650459150638,
             "volumeRatio": 1.0,
             "outerEdgeCount": 4,
             "innerWireCount": 1 },
  "written": true, "bytes": 4312, "codec": "brep", "format": 4,
  "sha256": "…",
  "refusal": null }
// result — not a prism
{ "prism": null, "written": false, "bytes": 0, "codec": "brep", "format": 4,
  "sha256": null,
  "refusal": { "code": "notAPrism",
               "message": "volume is 87% of endCapArea x length",
               "volumeRatio": 0.87 } }
```

**The key set is CONSTANT** across all three branches (prism + write, prism with
no `path`, refusal), so a reader parses one shape. `codec` / `format` always
report the byte form this verb writes — the value a caller records as the
`profile` source's pin — even on a branch that wrote nothing, where `bytes` is
`0` and `sha256` is `null`.

**Addressing is `bodyId` only.** An unknown or absent body is a recoverable
`REF_UNRESOLVED`, matching `QueryBodyTopology` — NOT `present:false`. A `BodyId`
is persistent, so a miss is a real resolve failure, not a stale snapshot-scoped
reference. There is deliberately no `present` field: the fence and the body
lookup consume both miss branches.

**The axis** is `axisHint` when supplied (normalized; a degenerate vector is
`PROTOCOL_ERROR`), else the longest axis-aligned bounding-box dimension, emitted
as an exact canonical basis vector. A bbox tie falls to X, then Y, then Z — a
cube has no distinguished axis and choosing one silently would be a guess.

**The end caps** are the two ANALYTIC planar faces (`BRepAdaptor_Surface`
reporting `GeomAbs_Plane`; a cap a translator stored as a degenerate B-spline is
not recognised in V1, and the refusal message says so rather than pretending the
body has no caps) whose orientation-corrected normal is
parallel/anti-parallel to the axis within 1e-6, one at each extreme along it,
each the LARGEST-area such face at its end. `endCap.topoKey` names the one at the
axis MINIMUM; that is the face the canonical frame is built from and the face
whose bytes are written. `lengthMm` is the **plane-to-plane distance between the
two end caps**, not a bounding-box extent — a `Bnd_Box` is inflated by the
shape's tolerance, and this number is multiplied into the prism-ness test.

**Prism-ness is proved, not assumed.** THREE tests must pass:

1. **No axis-perpendicular planar face lies strictly between the two end caps** —
   every collected candidate is within 1e-6 mm of one extreme or the other.
2. `|volume − endCapArea·lengthMm| ≤ 1e-6·volume`.
3. `|areaMin − areaMax| ≤ 1e-6·max(areaMin, areaMax)`.

Test 1 is structural and is the only one that catches a body the two
MEASUREMENTS both accept: a 20×20 stick fused end to end onto a 40×10 stick has
equal cap areas (400 mm²) and a volume that is exactly `endCapArea·lengthMm`, so
it passes 2 and 3 and would bake the 20×20 square as "the section". The step face
at the junction is the evidence. It cannot refuse a true prism — a prism's
lateral faces are PARALLEL to the axis and are never collected as candidates —
and it catches counterbores and internal steps for free.

Tests 2 and 3 carry the SAME 1e-6 margin on purpose. A tighter area gate has no
engineering meaning: the two caps of a real vendor extrusion are rounded
independently by whatever wrote the STEP, and at 1e-9 a 10 pm taper across a
20 mm edge would refuse a stick that is a prism by every measure a machinist has.
A taper that matters fails test 2 long before test 3 notices.

Failure is a refusal ANSWER (`ok:true`, `refusal.code:"notAPrism"`) carrying BOTH
measurements — `volumeRatio = volume / (endCapArea·lengthMm)` and
`areaDelta = |areaMin − areaMax| / max(areaMin, areaMax)` — so a cross-drilled or
tapered stick refuses honestly and says by how much, which is what lets an ingest
UI explain itself. Each is `0` when the refusal was reached before that
measurement ran (a null shape, fewer than two axis-perpendicular planar faces,
all such faces coplanar, or a face strictly between the caps); the refusal object
therefore has a CONSTANT key set, like the result that carries it. Nothing is
written on a refusal. `refusal` and `prism` are mutually exclusive and exactly one
is non-null. A failed canonical bake or a failed write to `path` is a recoverable
`OP_FAILED` (the `ExportGeometry` rule); an absent or non-integer `snapshotId`, a
degenerate `axisHint`, or a non-string `path` is `PROTOCOL_ERROR` (§8 malformed
`args`).

**The canonical bake** runs only when `path` is present and the body is a prism.
The end-cap face is copied and rigidly transformed so that: its plane is `z = 0`;
its orientation-corrected normal is `+Z` and its stored orientation is `FORWARD`;
its AREA centroid (`BRepGProp::SurfaceProperties`, holes subtracted) is the
origin; and its in-plane basis is the tie-broken principal frame below. The
result is written with `BinTools` at `format` (the version this worker writes),
and `sha256` is the SHA-256 of the bytes actually written — the value the caller
records verbatim as the `profile` source's `sha256`.

**The in-plane frame is tie-broken, normatively, and the rule depends only on the
SHAPE.** Take the principal in-plane angle θ of the area moment tensor about the
centroid (`GProp_GProps::MatrixOfInertia` on the centred face,
`θ = ½·atan2(2·Jxy, Jxx − Jyy)`). Which of the two principal axes θ names does
NOT matter: the candidate set is the four quarter-turns `{θ, θ+90°, θ+180°,
θ+270°}` either way, and the frame is ALWAYS selected from those four — never by
eigenvalue order and never by an eigenvector sign — by the rule below. When
`|L1 - L2| <= 1e-9*(L1 + L2)` the profile is in-plane isotropic, θ is defined as
`0`, and the four candidates are the quarter-turns of the shape-derived
intermediate frame described further down. The rule: for each candidate, list every vertex of the face expressed in that frame,
quantise each coordinate to 1e-7 mm, sort the list lexicographically, and take
the candidate whose sorted list is lexicographically smallest. A profile with a
true rotational symmetry produces IDENTICAL lists for several candidates, so the
tie is harmless — the transformed face is the same face either way. Selecting on
a raw eigenvector sign, or on the source's world-space orientation, is
FORBIDDEN: both make the blob a function of the input file's pose rather than of
its geometry, and content addressing then silently stops deduplicating two
ingests of the same physical profile.

**The isotropic branch is closed by a SHAPE-DERIVED seed, not by the eigen
solve.** When the two moments are equal every in-plane frame diagonalises the
tensor, so "the eigenvectors" are whatever basis the solve happened to be
expressed in — and a square, the commonest extrusion section there is, is exactly
that case. The tensor is therefore expressed in an intermediate frame whose first
axis is the in-plane direction from the centroid to the FIRST face vertex in
`TopExp` ordinal order, and the isotropic branch takes that intermediate frame as
its candidate pair. A world-seeded intermediate frame would satisfy the paragraph
above and still make a square's canonical bytes a function of its world pose.
There is consequently NO world-space fallback: a face offering no vertex off its
centroid (unreachable for any real profile — even a full circle carries its seam
vertex) fails the bake with `OP_FAILED` rather than canonicalising against an
arbitrary axis. A refusal a caller can see beats a blob that silently stops
deduplicating.

**Determinism.** For the same head and the same request, the JSON response and
the written bytes are byte-identical across fresh worker processes. There is no
randomness and no pointer/hash iteration; every face, wire, edge and vertex walk
is `TopExp::MapShapes` INDEXED-MAP ordinal order — the 1-based order `TopoKey`
itself is defined in, so `endCap.topoKey` and the frame's seed vertex are indexed
by the same rule the resolution ladder uses. (`ProjectFaceBoundary` states the
same determinism rule over `TopExp_Explorer` / `BRepTools_WireExplorer`; an
indexed map is the stricter instrument, because it additionally de-duplicates a
seam shared by two wires.) Byte equality is a claim about the SAME input,
not about two poses of one profile: a real rotation and its canonical undo are
not bit-exact in IEEE754, so two ingests of one physical extrusion agree to
rounding (measured ~2e-15 mm), which is what content addressing over a
tolerance-free byte form can honestly promise.

**Lane.** Kernel lane. It runs GProp plus one transform, not a build ladder, so
it forwards no cancel token: there is no long loop to interrupt.

**Why not an existing verb.** `ExportGeometry` flattens a body to its SOLIDS and
refuses one that has none, so it cannot emit a face. `QueryBodyTopology` returns
counts only, with no face addressing. `ProjectFaceBoundary` can describe a face's
boundary once someone has FOUND it, but only as 2D Line/Circle/Arc entities in a
caller-supplied UV, with a permanent lossy polyline fallback for every other
curve type — it cannot content-address a BRep blob, and locating the end cap is
the part this verb exists for.

#### ExportStep

```json
// req.args
{
  "path": "/tmp/onecad/export_cd34.step",
  "bodyIds": ["body_3"],
  "schema": "AP242DIS",
  "bodyNames":  { "body_3": "Bracket" },
  "bodyColors": { "body_3": [20, 40, 60, 255] },
  "faceColors": { "body_3": { "f:5": [200, 30, 30, 255] } },
  "snapshotId": 5012                          // OPTIONAL (WP-H, §7.6 Tessellate)
}
// result
{ "written": true, "bytes": 40211,
  "namedBodies": 1, "coloredFaces": 1, "unresolvedFaceColors": 0 }
```

`path`, `bodyIds` (omitted ⇒ every live body) and `schema` are the original
arguments; `bodyNames` / `bodyColors` / `faceColors` are **optional and additive**
(2026-08-17). All three absent is byte-identical to the pre-DI-5 request and the
worker writes geometry only.

`schema` is forwarded to OCCT's process-global `write.step.schema` knob, under an
`InterfaceStaticGuard` that restores the previous value — a leaked value would
re-schema every later export in the same worker. The knob is an ENUM: OCCT 8.0.1
accepts `AP214CD` / `AP214DIS` / `AP203` / `AP214IS` / `AP242DIS` and **nothing
else** (there is no `AP242IS`). A value it refuses is a loud recoverable
`OP_FAILED`, never a silent fallback to the AP214IS default. The app sends
`"AP242DIS"`.

Attributes are written through `STEPCAFControl_Writer` over a real XCAF document,
which is the only writer that can emit product names and `surface_style_usage`:

- **`bodyNames`** — `bodyId → string`, written as the body label's `TDataStd_Name`
  and read back by an importer as the STEP product name. An empty/absent name
  leaves the body unnamed.
- **`bodyColors`** — `bodyId → [r,g,b,a]`, u8 **sRGB**, written on the body's own
  label with `XCAFDoc_ColorSurf`. XCAF does not resolve a label colour downward, so
  a reader recovers it exactly the way `InspectStep` does: as the colour of every
  face that took no colour of its own.
- **`faceColors`** — `bodyId → { topoKey → [r,g,b,a] }`, written per face with
  `XCAFDoc_ColorSurf`.

Colour precedence per face, lowest first: the worker's own **import-derived**
colours (`BodyRecord::face_colors`, from an `ImportStep`), then `bodyColors`, then
`faceColors`. A file that came in coloured therefore leaves coloured even when the
user authored nothing, and anything the user did author wins.

**Face colours are keyed by `TopoKey`, and Rust resolves them.** The document
stores a face colour against a persistent `ElementId`; Rust maps each one to the
`TopoKey` it currently names (`QueryElement`) against the snapshot the export runs
on, and simply **omits** an id that does not resolve — a face an edit consumed, or
a re-bind the §7.5 ladder refused. Neither side may nudge a colour onto a
neighbouring ordinal: a wrong colour on a real face looks entirely successful,
which is the mis-bind class §7.5 exists to prevent. A `topoKey` that addresses no
face of that body is likewise dropped and counted in `unresolvedFaceColors`. This
is the one approved transient use of a `TopoKey` in a request — it is never
persisted.

`namedBodies` / `coloredFaces` / `unresolvedFaceColors` are advisory counts of what
the file actually carries.

#### ExportStl

```json
// req.args
{ "path": "/tmp/onecad/out.stl", "bodyIds": ["body_3"], "binary": true, "lod": "fine",
  "snapshotId": 5012 }                        // OPTIONAL (WP-H, §7.6 Tessellate)
// result
{ "written": true, "bytes": 120344, "triangleCount": 4012 }
```

#### ExportObj

```json
// req.args
{ "path": "/tmp/onecad/out.obj", "bodyIds": ["body_3"], "lod": "fine",
  "snapshotId": 5012 }                        // OPTIONAL (WP-H, §7.6 Tessellate)
// result
{ "written": true, "bytes": 98211 }
```

---

## 8. Error taxonomy

Errors are returned in a terminal `resp` with `ok:false` and an `error` object:

```json
{ "code": "OP_FAILED", "message": "human-readable", "detail": { … }, "retriable": false }
```

For recoverable kernel failures, `detail.diagnostics` MAY carry the bounded
structured array defined in §7.2. It is optional for compatibility. Readers
ignore malformed optional detail while retaining the valid top-level error.

Those entries carry the same optional `reasonCode` as a `planStep` diagnostic
(§7.2), with the same meaning and the same ≤64-byte bound:

```json
{ "code": "GEOMETRY_INVALID", "message": "Chamfer produced too many solids",
  "retriable": false,
  "detail": { "diagnostics": [
    { "severity": "error", "code": "GEOMETRY_INVALID",
      "reasonCode": "PUBLICATION_TOO_MANY_SOLIDS",
      "message": "Chamfer produced too many solids", "stage": "publication",
      "evidence": { "solidCount": 2 } } ] } }
```

The top-level `error.code` is **unchanged and remains this closed taxonomy** —
adding a refusal reason never adds a `code` value. A reader parses `error.code`
into a fixed enum, so an unrecognised value there would fail the whole frame;
that is precisely why the fine-grained reason rides `detail.diagnostics[].reasonCode`,
where an unknown value is ignorable.

`InspectStep` refuses exact canonical solid-order ties with `OP_FAILED` and
`detail.diagnostics[].reasonCode:"AMBIGUOUS_IMPORT_ORDER"`. The message retains
the same reason text. Identity ambiguity never adds a top-level error code or
requires connection teardown; changing the input is required before retrying.

| Class | `code` | Session effect | Recovery |
|-------|--------|----------------|----------|
| Recoverable op failure | `OP_FAILED` | scratch only — **session intact** | Rust discards scratch; user edits and retries |
| Reference unresolved | `REF_UNRESOLVED` | scratch only | as above (distinct from NeedsRepair — this is a hard resolve failure, e.g. input body missing) |
| Invalid geometry produced | `GEOMETRY_INVALID` | scratch only | as above |
| Unsupported op/param (known verb) | `UNSUPPORTED` | none | Rust reports the unsupported mode explicitly; supported bounded operation contracts are listed in [§7.3](#73-op-payload-schemas-vertical-slice) |
| Stale snapshot on a fenced read (`PreviewOp`, `PreviewPlan` — snapshot or epoch, `PrepareEdgeOp`, `AnalyzeEdgeOpRange`, `PrepareOffsetFace`, `ProjectToSketchPlane`, `ExtractPrismProfile`; and, when the OPTIONAL `snapshotId` is sent, `Tessellate`, `ExportGeometry`, `ExportStep`, `ExportStl`, `ExportObj`) | `STALE_PREVIEW` | none — head untouched, nothing written | caller re-picks / re-previews / re-reads the head once and re-issues against the fresh head snapshot ([§7.6](#76-geometry), [§7.8](#78-io)) |
| Cooperative cancellation | `CANCELLED` | in-flight job dropped; session intact | terminal frame always sent ([§3.5](#35-cancel-rust--worker)) |
| Protocol violation | `PROTOCOL_ERROR` | fatal | **restart worker** (no resync) |
| Worker crash / abnormal exit | *(no frame)* | fatal | **restart + replay** from last checkpoint/head; crash **circuit breaker** on repeated `(historyPrefixHash, opId, occtFingerprint)` |
| Timeout | *(Rust-side)* | Rust-enforced | see below |

`PROTOCOL_ERROR` covers two sub-cases:
- **Framing / envelope violation** (bad magic, over-cap length, malformed JSON,
  `NaN`/`Inf`, duplicate keys, chunk SHA-256 mismatch): the frame stream is
  unparseable — the reader tears down without resync; a terminal frame may not be
  produced.
- **Well-framed but protocol-illegal request** (**unknown verb**, mismatched
  `workerEpoch` or `expectedBaseHash` — the D4 fencing tokens; a stale
  `documentRevision` is **not** an error, [§2](#2-identifier--scalar-types)/[§7.2](#72-regen--executeplan) — malformed `args`; exception: a mismatched
  `workerEpoch` on the read-only [`PreviewPlan`](#previewplan) is `STALE_PREVIEW`,
  because a preview publishes nothing and is merely late): the frame parsed, so the worker
  replies with a terminal `resp` `ok:false` `error.code:"PROTOCOL_ERROR"`. Rust
  reconciles (`GetWorkerHead`) or restarts per severity.

**Timeouts** are enforced by **Rust**, not the worker:
- `SolveDrag`: **250 ms**. On timeout Rust drops the stale drag (latest-wins) and
  keeps the gesture; the frontend keeps its 120 Hz preview.
- `Tessellate`: **30 s**. On timeout Rust cancels the request and may retry at a
  coarser LOD.
- Hung worker: ping (`GetWorkerHead`) every **5 s**, ×2 misses → `SIGKILL` →
  restart. Since kernel-hardening WP-H (2026-09-05) the ping is answered from
  the worker's status thread, so a missed ping means the PROCESS is unresponsive,
  not that an op is long.
- **Ordinary solver deadline**: `SketchUpsert` and `SketchRegions` use the
  shared host's configurable default deadline (30 s production), measured from
  host dispatch and including protocol write/mailbox wait. The host signals only
  the current generation and connection's supervisor on expiry. The command's
  completion is unknown, not rejected; no automatic retry is allowed. Healthy
  status pings do not override an overdue active solver or this host deadline.
  Late terminal responses cannot publish into a replacement generation. A
  completed request is excluded from wedge decisions even when a status snapshot
  was taken immediately before its terminal write. In-process force-stop uses
  the existing bounded abandon-once/relaunch-required policy.

- **Wedged op** (WP-H): Rust reads `GetWorkerHead.inflightJobs` (legacy `inflight` fallback) on every ping and
  `SIGKILL`s + restarts when `sinceProgressMs` exceeds the verb's wall deadline —
  `ExecutePlan` and `PreviewPlan` **180 s**, `Tessellate` and the `Export*` writers **60 s**, every
  other kernel-lane verb **30 s** — measured since the job's last progress /
  event / chunk frame (its start when it emitted none), so a legitimately long
  op that streams progress is never killed, and a genuinely deadlocked OCCT call
  always is. Recorded limit at this build: the worker emits non-terminal frames
  only as `planStep` events, so for every single-verb job (`Tessellate`, the
  writers, `SaveCheckpoint`, `BindElementIds`, …) `sinceProgressMs == ageMs`
  and the deadline is a plain wall clock; a multi-step `ExecutePlan` restarts
  its clock at every step. Emitting `progress` from the long OCCT phases
  (STEP transfer, meshing) is WP-K's job. A wedge kill is an abnormal exit for every rule in this section:
  restart + replay from the head, the in-flight plan fails to Rust as a worker
  crash (the document stays at its last published head), and the in-flight
  `(historyPrefixHash, opId, occtFingerprint)` feeds the crash circuit breaker
  exactly as a crash does, so a deterministic hang trips the breaker instead of
  looping. The death is a DISTINCT reason (`Wedged`, naming the verb and both
  ages — exit codes and deaths are protocol signals), never reported as a ping
  timeout. Rust-side ordering rule for the `Drop` guard's `DiscardPrepared`
  (§7.2): a new `ExecutePlan` waits (bounded) for any pending detached discard
  before it is sent, so the one-scratch rule never refuses the plan that
  follows a dropped one. Per-verb REQUEST timeouts — `SolveDrag` 250 ms, `Tessellate` 30 s,
  `AnalyzeEdgeOpRange` **10 s** (a liveness abort that returns an error to the
  caller) — are policy and unchanged; the wedge deadline is the process-level
  backstop behind all of them.

**`OP_FAILED`, `REF_UNRESOLVED`, `GEOMETRY_INVALID`, `UNSUPPORTED`, and
`STALE_PREVIEW` are *recoverable*: the worker's active session is untouched (all
work was in scratch, or — for a preview — never touched the head at all).
Rust reports the failure and the document stays editable.**

**NeedsRepair is NOT an error.** It is per-step **state** inside `PlanPrepared`
(`perStepResults[].status = "needsRepair"`, payload in the step `event`'s
`needsRepair[]`). It is never returned in an `error` object, in any of the three
languages. A plan that hits NeedsRepair at step `m` still prepares snapshot `m−1`
and returns a successful `PlanPrepared` (`stoppedReason:"needsRepair"`).

---

## 9. NeedsRepair payload

Emitted in a `planStep` event's `needsRepair[]` and echoed by `ResolveRefs`. It is
STATE (see [§8](#8-error-taxonomy)).

```json
{
  "refId": "op_5.input0",
  "elementId": "el_…4a1",
  "ladderFailed": "descriptor",          // "history" | "descriptor"
  "reason": "ambiguous",                 // "ambiguous" | "no-candidates" | "low-confidence"
                                         //   | "ordinal-permutation" (Rust-seeded only)
                                         //   | "legacyReferenceFace" (op-built, Chamfer only)
                                         //   | "mateAxisReversed" | "mateSeatOffFace" (op-built, PlaceComponent only)
                                         //   | "sketchHostNonPlanar" | "sketchSeatOffFace"
                                         //   | "sketchFrameIllConditioned" | "sketchFrameInvalid"
                                         //   | "sketchSeatUnmeasurable" (op-built, Sketch only)
                                         //   | "unknown-origin" | "ambiguous-origin"
                                         //   | "ownership-mismatch" (FeaturePattern only)
  "scoringVersion": 6,                   // = resolverVersion the scores were computed under
  "seedEdgeId": "el_…e14",               // OPTIONAL — only with reason "legacyReferenceFace"
  "resolvedAxis": [0, 0, -1],            // OPTIONAL — only with reason "mateAxisReversed"
  "frozenAxis": [0, 0, 1],               // OPTIONAL — only with reason "mateAxisReversed"
  "resolvedSidedness": "hole",           // OPTIONAL — only with reason "mateAxisReversed", when measured
  "instance": 1,                         // OPTIONAL — FeaturePattern only, 1-based non-seed instance
  "sourceRecordId": "op_4",              // OPTIONAL — FeaturePattern only
  "inputIndex": 0,                       // OPTIONAL — FeaturePattern only, slot of the source's inputs[]
  "candidates": [
    {
      "topoKey": "f:31",
      "score": 0.91,                     // normalized [0,1], versioned (§10)
      "margin": 0.00,                    // score1 − score2
      "worldPos": [12.0, 3.5, 0.0],
      "label": "Keep the component's direction",   // OPTIONAL — op-built items only
      "summary": "planar face, area≈120mm²",
      "featureContributions": { "surfaceType": 0.2, "area": 0.25, "normal": 0.2,
                                "adjacency": 0.15, "anchor": 0.11 }
    },
    { "topoKey": "f:44", "score": 0.91, "margin": 0.00, "worldPos": [12.0,-3.5,0.0],
      "summary": "planar face, area≈120mm²", "featureContributions": { } }
  ],
  "anchor": { "worldPoint": [12.0,3.5,0.0], "surfaceUv": [0.25,0.75],
              "localFrame": { … }, "adjacencyHint": "d41d8cd9…" },
  "uiLabel": "Fillet edge on right pocket"
}
```

- `ladderFailed`: the ladder level that could not decide (`history` = OCCT history
  gave no/ambiguous mapping; `descriptor` = descriptor+anchor matching was
  ambiguous/low-confidence).
- `scoringVersion`: the `resolverVersion` (§10) the candidate scores were computed
  under. Present on every NeedsRepair evidence payload so a repair UI / a
  Rust-side policy knows which normalized-scoring scheme produced the numbers.
  This is the version the **worker actually scored under**, which is not required to
  equal the `policyVersions.resolverVersion` Rust pinned in §7.2 — that axis gates
  checkpoint-cache compatibility. When the two differ, this field wins for
  interpreting the numbers in THIS payload.
- **FeaturePattern producer-binding repairs** (`op.featurePattern`, §7.3): a
  `NeedsRepair` item raised while replaying a pattern instance additionally carries
  `instance` (1-based non-seed instance), `sourceRecordId` (the selected source
  record whose input failed) and `inputIndex` (its `inputs[]` slot). Two `refId`
  forms occur: `<sourceRecordId>.input<N>` when the refusal precedes instantiation
  (missing / incomplete / out-of-range / hash- or ownership-mismatched
  resolved-input evidence — `reason` `no-candidates`, `ladderFailed`
  `"descriptor"`, no ladder ran), and
  `<instance-virtual-opId>.input<N>` once the instance's virtual op exists. On the
  producer-binding path the worker also emits the `reason` tokens `unknown-origin`,
  `ambiguous-origin` (the ledger cannot name the input's producer) and
  `ownership-mismatch` (an existing partition entry whose effective owner is not the
  expected selected producer, or a retained host face whose live claim no longer
  matches its evidence). None of the three is a ladder outcome and none carries
  candidates. The Rust reader keeps each token as its own variant and the three
  extras as typed OPTIONAL fields (ONECAD-30), omitted when absent, through the
  stored repair state and the repair DTOs; `sourceRecordId` is read as an opaque
  string. A reader without the variants degrades them per the tolerance rule below.
  In the `<instance-virtual-opId>` form `refId` and `elementId` name nothing a
  document holds, so a client MUST use the extras to say what to repair.
  `ladderFailed` stays inside the closed enum on every one of these items.
  Executable coverage: `fixtures/feature_pattern_repair.ndjson` pins the
  pre-instantiation form with `no-candidates`,
  `fixtures/feature_pattern_unknown_origin.ndjson` the virtual form with
  `unknown-origin`; `ambiguous-origin` and `ownership-mismatch` are pinned by the
  worker unit test `worker/tests/test_feature_pattern.cpp` and by Rust parse tests.
- `reason`: the tokens above. `ambiguous` / `no-candidates` / `low-confidence`
  are ladder outcomes a **worker** may emit. **`legacyReferenceFace` is
  worker-emitted but OP-BUILT, not a ladder outcome** (kernel-hardening WP-F,
  2026-09-03): a Chamfer carrying `distance2`/`angleDeg` without
  [`referenceFaces`](#73-op-payload-schemas-vertical-slice) halts with one such
  item per contour once an upstream edit makes its ordinal-derived reference face
  untrustworthy. The item's `refId` names an EMPTY slot (`<opId>.input<N+i>`), its
  `elementId` is `""`, `ladderFailed` is `"descriptor"` (closed enum; no ladder ran),
  `seedEdgeId` carries the contour edge the repair must pair the chosen face with,
  and `candidates[]` are exactly that edge's adjacent faces at a deliberate tie
  (`score` 0.5, `margin` 0.0). The item's own `candidates[]` are DISPLAY evidence
  only: their TopoKeys are ordinals of the scratch predecessor the halted plan ran
  on and MUST NOT be promoted (§7.5 forbids ordinal reuse across snapshots). Repair
  is a CREATE, not a rebind — no stored ref exists at the slot, so `stored_input_ref`
  hydration does not apply. Rust answers the `ResolveRefs` dry-run for such a
  `refId` by re-deriving the candidates LIVE on the echoed head snapshot. The halted
  step never committed, so the seed edge's binding on the scratch state died with
  it and `seedEdgeId` is NOT addressable on the head by id (measured 2026-09-04:
  `PrepareEdgeOp{ pickedEdges:[{ elementId }] }` answers `REF_UNRESOLVED`). Rust
  therefore first resolves the seed edge on the head through the §10 ladder from
  the record's own stored typed edge ref (`edges[i]` where
  `edgeIds[i] == seedEdgeId`; a `ResolveRefs` dry-run), and only an `autoBind` /
  `unchanged` outcome yields a head TopoKey; it then calls
  `PrepareEdgeOp{ snapshotId, mode:"Chamfer", pickedEdges:[{ bodyId, topoKey }],
  chainTangentEdges }` (or `{ elementId }` when the outcome was `unchanged` and the
  stored id still binds — §7.6 accepts either address) and takes `adjacentFaces` of
  the picked entry, scored 0.5 / margin 0.0 in list order with each candidate's
  `worldPos`/`summary` measured by `QueryElement` on the same head (a face the head
  cannot measure is DROPPED, never guessed), echoing `{ snapshotId, revision, bodyId }`
  per §7.5. A
  seed edge the ladder cannot bind on the head (it is itself `NeedsRepair`, or gone)
  ⇒ `no-candidates` — the edge's own repair comes first. No new wire field is
  needed for this. The client promotes the chosen TopoKey against that echoed
  snapshot and sends `EditOperationInput` with
  `InputPath::ChamferReferenceFace { index, edgeId }` — `index` the `i` of the
  item's `refId`, `edgeId` the item's `seedEdgeId` verbatim — and the promoted
  face's typed `ElementRef` as the payload; Rust writes the pair
  `{ edgeId, faceId }` plus the typed ref in one undo step and refuses the command
  when `edgeId` is not an entry of `edgeIds`. **`ordinal-permutation` is
  Rust-seeded only** (VF-B6): it marks a reference standing on an N-body op's
  ordinal child `body_<opId>:<k>` whose [§7.2 `rankKey`](#72-regen--executeplan)
  evidence shows the ordinals permuted under a parametric edit — the ref would
  otherwise re-resolve cleanly to the WRONG solid. A worker MUST NOT emit it.
  **`mateAxisReversed` and `mateSeatOffFace` are worker-emitted, OP-BUILT by
  `PlaceComponent`** (kernel-hardening WP-I, 2026-09-04; §7.3 `mate`). Both ride
  an `Ok` step exactly like the existing unresolved-mate item (the component
  publishes at its frozen `placement`), `ladderFailed` is `"descriptor"` (closed
  enum; the ladder itself resolved), `refId` is `<opId>.input0` — the slot the
  worker already addresses the mate ref by (`element_refs_mut` returns
  `mate.target` at index 0, the same id the existing unresolved-mate item uses;
  Rust's repair path parses only `.input<N>`), `elementId` is the resolved
  target's id. `RepairItem` has no catch-all for unknown keys, so `resolvedAxis`
  / `frozenAxis` are TYPED optional fields on the Rust reader. `mateAxisReversed` carries `resolvedAxis` and
  `frozenAxis` and exactly TWO candidates on the SAME resolved face — its TopoKey,
  its centre as `worldPos` (identical on both), a deliberate tie (`score` 0.5,
  `margin` 0.0) — that differ only in `label`: `"Keep the component's direction"` first, `"Follow the
  reversed axis"` second, plus `resolvedSidedness` when it was measured. Repair
  is NOT a rebind: the client sends `RepairMateAxis { record,
  keepWorldDirection, resolvedAxis, resolvedSidedness? }` (the last two copied
  from the item) — `true` toggles `mate.flipped`, both values re-freeze
  `mate.targetAxis` to `resolvedAxis` and, when `resolvedSidedness` is present,
  `mate.targetSidedness` to it (absent ⇒ the stored sidedness is kept, never
  cleared) — one undo step, validated like every edit; the next regen is then a
  fixed point. `mateSeatOffFace` carries the
  resolved face as its single candidate (`score` 1.0, `margin` 1.0, `worldPos` the
  nearest point of the face to the seat) and has NO repair command: the fix is to
  move or re-mate the component, and the item says so in `uiLabel`.
  **The five `sketch*` reasons are worker-emitted, OP-BUILT by the `Sketch` step**
  (UX-2026-09-14 WP-1, 2026-09-15; §7.3 `hostFace`). Unlike the two mate reasons
  they ride a step that publishes NO geometry, so the step is `needsRepair` and the
  plan stops at `m−1` — the sketch itself is Rust-owned document state and stays
  in the document at its AUTHORED frame; what halts is every downstream feature
  that would otherwise cut against a guessed plane. `ladderFailed` is
  `"descriptor"` (closed enum; for four of the five the ladder itself resolved),
  `refId` is `"<opId>.input0"` — the slot `element_refs_mut`'s `Sketch` arm returns
  `host_face` at, and the addressing `parse_input_ref_id` already understands — and
  `elementId` is the stored host-face id. Each carries the resolved face as its
  single candidate where one was resolved:
  - `sketchHostNonPlanar` — the resolved host's surface type is not a plane. A
    surface-TYPE predicate with no distance epsilon: an approximately planar
    cylinder or spline is refused, never fitted.
  - `sketchSeatOffFace` — the transported attachment anchor classifies `OUT`
    against the resolved face (the face shrank past the sketch). NOT the plane
    origin: an annular face legitimately places that in its own hole.
  - `sketchSeatUnmeasurable` — the classification returned `UNKNOWN` or threw, or
    the `hostFace` carries no usable anchor. "Unmeasurable" is never "seated".
  - `sketchFrameIllConditioned` — the authored X axis lies along the resolved
    normal (`h ≤ τGS`). The item MAY carry an OPTIONAL `fallbackPlane`
    (`{kind:"custom",origin,xAxis,yAxis,normal}`) as repair EVIDENCE; a reader MUST
    NOT apply it automatically, because that fallback is discontinuous at the
    singularity.
  - `sketchFrameInvalid` — the STORED frame is not a finite, unit, orthogonal,
    right-handed basis. Never silently corrected: correcting a left-handed basis
    would mirror every stored `(u,v)`.
  A host that could not be RESOLVED reports the ordinary ladder token from the same
  slot and halts: `no-candidates` when its body is absent, and `ambiguous` /
  `low-confidence` — with the ladder's own ranked `candidates[]` — when the resolver
  looked for it and could not pick it out confidently (see §7.3 `hostFace`). There
  is no repair COMMAND for any of the five reasons above, nor for those: the fix is
  to re-pick the host face (or move the sketch), and `uiLabel` says so.
  **Readers MUST tolerate an unknown `reason` token** rather than failing the
  payload; a Rust reader degrades an unrecognized token to an opaque `unknown` so an
  older release can still open a document written by a newer one.
- `candidates[]` is sorted by `score` descending; a symmetric tie (equal scores,
  `margin` below the policy margin) MUST produce NeedsRepair, never a guess (false
  positive is worse than false negative).
- Repair is performed by **Rust** (rewrite the OperationRecord ref + re-regen);
  there is **no worker `BindRepair` verb**.

---

## 10. Resolution ladder

Worker-side, executed inside each plan step's input binding. Returns full typed
evidence so the policy can later move to Rust.

**Ladder:**

1. **OCCT history** — consult the modified/generated maps of **all** ops in the
   step's builders (not just booleans); builder objects are kept alive for the
   step. Images are deduplicated by TopoDS identity. A unique image auto-binds;
   multiple images pass the same confidence/margin gate. `Modified()` contributes
   `0.09` provenance confidence, deliberately below the `0.10` margin: it cannot
   resolve an otherwise tied Modified/Generated pair by itself.
2. **Descriptor matching with anchor narrowing** — for unresolved refs, match the
   frozen `intent.descriptor` against candidate elements; narrow ambiguity using
   the `anchor` (world point, surface UV, local frame, adjacency hint).
3. **Confidence gate → NeedsRepair** — if no confident unique match, emit
   NeedsRepair ([§9](#9-needsrepair-payload)).

**Descriptor** (evidence, never identity — Invariant 2). Ported from OneCAD-CPP
`ElementMap.h`: an `ElementDescriptor` of `{shapeType, center, size (bbox
diagonal), magnitude (area/length/volume), surfaceType, curveType, normal,
tangent, hasNormal, hasTangent, adjacencyHash}` plus, since resolverVersion 4,
the signed `outward` direction with `hasOutward` (additive; scored, but NOT part
of the match key, so its arrival moves no descriptor hash), quantized into a match key
(shape/surface/curve type + quantized center xyz + normal xyz + tangent xyz +
size + magnitude + adjacencyHash). Quantization step **`1e-6`**
(`llround(value / 1e-6)`). Hashing **FNV-1a 64-bit** (offset basis
`14695981039346656037`, prime `1099511628211`). `adjacencyHash` is FNV-1a over
sorted quantized incident-edge lengths (faces) or magnitude + vertex offsets +
count (edges). This is `quantizationVersion = 1` / `descriptorVersion = 1`.

**Scoring (REDESIGNED — normalized).** OneCAD-CPP's `score()` is an unbounded,
scale-dependent cost that cannot express the locked policy; this protocol replaces
it with a **normalized `[0,1]` versioned confidence** (`resolverVersion = 6`;
version 3 added Modified-channel provenance at the history rung; version 2 added
the edit-scoped veto and proportional anchor scale; version 1 had neither).
Version 4 adds the signed `outward` sidedness feature and the relative,
shape-measured anchor — see "Sidedness and the relative anchor" below.
Higher = better match. Policy:

- **Auto-bind iff** `score1 ≥ 0.85` **AND** `(score1 − score2) ≥ 0.10`
  (score1/score2 = best/second-best candidate) **AND the edit-scoped
  descriptor-tie veto below does not fire**.
- Otherwise, attempt anchor narrowing; if still not confident ⇒ NeedsRepair.
- For a set of referenced elements, use **min-cost assignment** over the
  **referenced-only** candidate sets (greedy is a documented counterexample —
  never greedy).
- **Repeated input identity.** Generic predecessor resolution groups exact input
  JSON copies naming the same semantic element before assignment. Each input
  slot retains its own `refId` and binding/repair evidence; the element is minted
  once. Untracked inputs that reuse one `elementId` with nonidentical evidence
  (including different owning bodies or kinds) produce NeedsRepair before any
  mint. Distinct element identities still compete in the joint assignment;
  scoring thresholds and `resolverVersion` remain unchanged.
- **`originSlot` pool narrowing (ONECAD-361).** In generic input resolution and
  `ResolveRefs` only, a ref whose `intent.descriptor.originSlot` is present
  ([§7.5](#acquireelementids), §7.3 Hole) admits only candidates whose live
  topology-owner claim is Known with exactly that producer `recordId` and
  `slot`. A non-admitted (ref, candidate) pair is never scored, ranked or
  counted as a rival, and costs what an empty assignment column costs; the
  min-cost assignment still spans every referenced ref of the step, slotted or
  not, so two distinct element identities never bind one shape. A ref left without an admitted
  candidate halts `no-candidates`. Op-internal ladders do not narrow by slot.
  Refs without the member score exactly as before, so `resolverVersion` stays
  `6`.
- **`generatorSlot` gated narrowing (2026-11-04).** Same paths as `originSlot`
  (generic input resolution, `ResolveRefs`). A ref with no `originSlot` and a
  `descriptor.generatorSlot` (§7.5) is narrowed to candidates whose live claim
  is Known, Generator-scoped, with exactly that `recordId` and `slot`, but ONLY
  if the body still holds at least one Known Generator claim by that
  `recordId`, and only if EVERY live holder of that (`recordId`, `slot`) on the
  body is pristine (§7.3). If any holder is non-pristine there is no narrowing
  and the ref resolves unnarrowed, as it did before: a trimmed continuation is
  not proof of lineage (an edit can leave a disjoint remnant as the single
  image), and a false positive is worse than a false negative. With no holder at
  all the pool stays narrowed (empty, `no-candidates`). Limitation: a
  Modified-but-intact edge loses the narrowing benefit; that is fail-safe.
  Semantics: `side:<entityId>` names the wall of that sketch entity in the
  CURRENT profile. When an upstream edit moves the extruded region or changes
  which piece of the entity bounds it, the pristine holder may be a
  geometrically different wall; it is bound as the same generator element
  (descriptor scoring still applies; a flipped wall fails the outward term).
  If the gate is closed (a later Boolean/Shell/Transform erased provenance, or
  the record is not live) there is no narrowing and the ref resolves as it did
  before. `originSlot` takes precedence when both are present. A pool left with
  one admitted candidate still needs score ≥ 0.85 and margin ≥ 0.10 to bind, but
  a generator-narrowed pool of ONE candidate is NOT subject to the post-edit
  anchor veto (that veto needs ≥ 2 admitted candidates): the slot, not a tie
  break, is the evidence there. A slot naming a vanished profile edge admits
  nothing and halts `no-candidates`. Refs without the member score exactly as
  before, so `resolverVersion` stays `6`. Cross-build: an older worker ignores
  `generatorSlot` (a congruent twin fails closed to NeedsRepair) while a newer
  worker binds the authored element, at the same `resolverVersion` 6.
- **Lineage semantics for split/merge are explicit: no forced 1:1.** A split may
  map one prior element to several successors; a merge, several to one. The
  assignment respects declared lineage rather than forcing bijection.
- A **symmetric tie** (e.g. `0.91` vs `0.91`, margin `< 0.10`) ⇒ NeedsRepair. A
  false positive (wrong silent bind) is strictly worse than a false negative
  (asking the user).
- The **anchor proximity feature scales by `max(0.5 × bodyDiagonal, 1e-7)`** — the
  floor is a divide-by-zero guard, NOT a modelling-scale constant. (In
  `resolverVersion = 1` it was `1.0`, which silently stopped being proportional for
  every body under 2 mm across: on a sub-millimetre part every candidate sat a
  small fraction of a millimetre from the anchor, every anchor similarity collapsed
  towards 1, the margin vanished and the whole part became un-resolvable. The
  degenerate-bbox case is already floored at `1.0` when the diagonal is computed.)

**Edit-scoped descriptor-tie veto (`resolverVersion = 2`).** Congruent twins — two
sub-shapes with identical type, magnitude, direction and adjacency hash — tie
EXACTLY in descriptor space, so the `anchor` is the only feature that can separate
them. Whether letting it do so is correct depends on something the worker cannot
see in the geometry:

- On a **no-edit replay** — a `RevertToEnd` lane with no [§7.2](#72-regen--executeplan)
  `editedFrom` (open, rollback, undo, redo) — the geometry is rebuilt exactly as the
  ref was authored against, so the stored anchor **MAY decide** the tie.
- A [§7.5](#75-element-identity) `ResolveRefs` dry run resolves against the head;
  its `editContext.postUpstreamEdit` (ONECAD-537) declares that every ref's stored
  anchor predates an upstream content edit the head reflects, and the veto below
  then applies to every ref in that request exactly as to a ref owned by a step
  `> editedFrom`.
- After an **upstream content edit** (`editedFrom = k`, for refs owned by a step
  `> k`) the geometry moved out from under the stored anchor, which can now sit
  closer to a twin than to the real element. There the anchor is precisely the
  evidence the edit invalidated, so **it MUST NOT decide**: the worker emits
  NeedsRepair with `reason: "ambiguous"` and both candidates in the evidence.

Normatively, for a ref owned by a step `> editedFrom`, auto-bind is REFUSED when:

1. **Descriptor tie** — the assigned candidate and its best rival are separated by
   **less than `0.02` in DESCRIPTOR-ONLY score**: the same weighted confidence
   recomputed with the `anchor` feature removed and renormalized over the remaining
   weights, with the `anchor` feature having contributed at all. The comparison is
   signed, so it also refuses when the anchor overrode a descriptor-BETTER rival.
   `0.02` is an order of magnitude below the `0.10` margin gate on purpose — the
   veto must fire only where the descriptor genuinely cannot tell candidates apart
   (congruent twins separate by exactly `0`), never merely because descriptor
   evidence is weak.
A post-edit anchor that lies exactly on a candidate does not override this refusal:
a congruent twin may have moved onto the stale point. This fail-closed rule can
produce a repair false-positive when an upstream edit genuinely left one of several
descriptor-tied elements in place; without lineage, silently choosing is unsound.

Note the two version fields answer different questions and MAY differ: §7.2
`policyVersions.resolverVersion` is the axis **Rust pins** (it gates checkpoint-cache
compatibility), while [§9](#9-needsrepair-payload) `scoringVersion` is the version
the **worker actually scored under** and is the authority for interpreting the
numbers in a payload.

The worker returns, per ref: candidates, `featureContributions`, `score`,
`margin`, and the ladder level reached — full evidence for repair UI and for
moving policy to Rust later.

**History-channel provenance (`resolverVersion = 3`).** Generated images are kept
in the candidate union because some builders expose the only successor there, but
generated side topology must not erase stronger direct lineage. A Modified image
therefore adds `0.09` to its normalized history score (clamped to `1.0`). The value
is strictly below the locked `0.10` margin, so a descriptor/anchor tie still emits
NeedsRepair; the underlying geometry evidence must supply the remaining separation.

**Sidedness and the relative anchor (`resolverVersion = 4`, kernel-hardening
WP-A, 2026-09-02).** Measured on version 3: a Ø6 hole seated on the top face of a
100×100×5 plate, and a fillet on one of its top rim edges, were **NeedsRepair at
commit** — before any edit. The top and bottom caps (and the top and bottom rim
edges) are exact descriptor twins: same type, same area/length, `|normal|` /
`|tangent|` identical, and an adjacency hash built from sorted edge lengths
(faces) or centre-relative vertex offsets (edges). The only separator was the
anchor feature, scaled by half the body diagonal (70.8 mm), so a 5 mm separation
was worth `0.25 × 5/70.8 = 0.018` of margin against a `0.10` gate. Every regen
replays from step 0 with an empty partition, so that gate decided every ref every
time. Two changes:

- **`outward` — signed sidedness.** The descriptor gains an OUTWARD unit direction:
  a face's outward normal (surface normal × face orientation in its body); an
  edge's normalized sum of its adjacent faces' outward normals, each evaluated at
  the point nearest the edge midpoint. It rides in `intent.descriptor` as
  `"outward": [x,y,z]` — ADDITIVE and OPTIONAL: a descriptor computed without a
  body (and every pre-v4 record) omits it, and a ref without it scores exactly as
  in version 3. Feature weight `0.20`, similarity `max(0, outward·outward)`. It
  REPLACES the unsigned face `normal` feature (which deliberately kept a mirror
  twin tied) and JOINS the edge `tangent` feature. Opposite caps score `0`; a rim
  edge and its twin on the opposite rim (`+Z+side` vs `−Z+side`) score `0`; two
  identical SAME-FACING faces (two bosses, two halves of a split top) still tie —
  that remains the margin gate's NeedsRepair, never a guess. Consequence for
  authoring: an element promoted WITHOUT an anchor is no longer an automatic tie
  with its opposite-facing twin; a genuine tie needs a same-facing twin.
- **Shape-measured anchor + the anchor-decisive tie-break.** At the descriptor
  rung the anchor feature measures the pick point's distance to each candidate
  SUB-SHAPE (`BRepExtrema`, centroid fallback) instead of to its bbox centre; the
  scale stays the version-2 `0.5 × bodyDiagonal`. On top of the `0.85` / `0.10`
  gates, when the best two candidates TIE in descriptor space (same-facing twins,
  or an anchor-only ref such as a Hole seat) the pick is allowed to decide below
  the `0.10` margin iff it lies ON the winner — within **0.01 mm**, the anchor
  separation floor, deliberately NOT the veto's wider anchor-exact band (`0.05 ×
  0.5 × bodyDiagonal`, ≈ 3.5 mm on a 100 mm plate, which would let a pick left 3 mm
  from a congruent twin after an upstream edit bind to the twin) — and every rival
  is at least **10×** farther than `max(winnerDistance, 0.01 mm)`. A pick made on one of two identical bosses names
  that boss; two candidates both at the pick (a shared vertex, a split through the
  pick point) still tie. The history rung keeps the centroid form — a pick the op
  itself carved away (a hole drilled AT the pick) would otherwise be equidistant
  from the modified face and the wall generated inside it — and now drops
  cross-kind images (a face's section edges, an edge's split vertices) before
  scoring, so they can no longer turn a unique same-kind successor into an
  "ambiguous" split. A relative `rival/(d+rival)` anchor was tried and rejected: it
  credits a decoy parked at a stale anchor and lets a far-away congruent corner
  bind after a destructive edit. The edit-scoped veto, its carve-out and the
  min-cost assignment are unchanged.

The reported `scoringVersion` (§9) moves 3 → 4; Rust's `policyVersions.resolverVersion`
(§7.2, the checkpoint-compatibility axis) stays 1 — whether a v3-minted checkpoint
partition may be restored under v4 scoring is a recorded open item. Pinned by `worker/tests/test_wp6_ladder.cpp` (v4 cases), the real-worker
probes `hole_ops.rs::plate_hole_survives_commit_and_reopen` and
`topology_rebind.rs::plate_top_edge_fillet_survives_commit_and_reopen`, and the
`scoringVersion` fixtures.

**Clean-replay anchor reinforcement (`resolverVersion = 5`, 2026-09-12).** Version
4 allowed a below-`0.10` margin anchor decision only when the assigned candidate
and score runner tied in descriptor-only space. Version 5 additionally permits
that decision only when there is no upstream-edit claim and no checkpoint-fallback
replay, the pick lies on the winner within `0.01 mm`, every rival is at least 10
times farther, and the winner's descriptor-only score is not lower than any
rival's. A descriptor-better rival, a point shared by two candidates, an upstream
edit, or a fallback replay retains version 4's NeedsRepair behavior. The
edit-scoped congruent-twin veto and all global score/margin thresholds are unchanged.

**Post-edit exact-anchor refusal (`resolverVersion = 6`, 2026-09-12).** A
descriptor tie downstream of `editedFrom` always refuses, even when one candidate
lies exactly on the stored anchor. Exactness cannot distinguish an unchanged
element from a congruent twin moved onto the stale point. Clean/no-edit replay keeps
version 5 behavior. This deliberately prefers a repair false-positive over a silent
wrong bind when post-edit lineage is insufficient.

---

## 11. Invariants

Copied verbatim from the migration plan ("Invariants (test-enforced)"). Every verb
in this contract is defined so as not to violate them; the golden fixtures enforce
them.

1. ElementId never changes because geometry changed.
2. Descriptors are evidence never identity.
3. Every op resolves inputs on its exact predecessor snapshot (never overwrite
   stored input anchor with op's own output).
4. Published bodies/maps/signatures/meshes share one snapshot id.
5. Same plan+base+policies+fingerprint ⇒ identical lifecycle/mappings/quantized
   signatures.
6. Failure at m publishes ≤ m−1.
7. Incompatible cache degrades performance never correctness.

---

## 12. Signatures

**Three** signatures per step (counts alone cannot detect symmetric ElementId
swaps). All are 64-bit FNV-1a hex strings (`signatureVersion = 1`):

- `geometry` — over per-body counts (faces/edges/vertices), quantized bbox, and
  adjacency structure.
- `bodyLifecycle` — over the ordered body create/modify/delete/split/merge events
  of the step.
- `referencedBinding` — over the `(refId → ElementId)` bindings the step produced
  for **referenced** elements (catches symmetric swaps that leave counts intact).

They appear in `planStep` events, `SaveCheckpoint`, and `PlanPrepared` summaries,
and back Invariant 5 and checkpoint drift detection.

---

## 13. Versioning/change policy

- `protocolVersion` is `1`. A wire-incompatible change bumps it; the handshake
  negotiates and Rust refuses an unknown major.
- The independent version axes carried in the handshake and checkpoint envelopes —
  `quantizationVersion`, `descriptorVersion`, `resolverVersion`,
  `signatureVersion`, `solverPolicyVersion`, `occtFingerprint`,
  `artifactSchemaVersion` — evolve separately; a mismatch degrades caches to
  replay, never correctness (Invariant 7).
- **Any change to this file, to `mesh_format.md`, to the `Descriptor.*`
  computation, or to a serde/nlohmann schema requires a fixture bump
  (`protocol/fixtures/`) + cross-track sign-off (worker + Rust + orchestrator).**
- Golden fixtures in `protocol/fixtures/` are the executable form of this
  contract; both sides run them in CI.
- **App and worker deploy LOCKSTEP, by construction.** The worker ships as a Tauri
  `bundle.externalBin` sidecar staged into the app bundle, so a build cannot pair a
  new Rust side with an old worker binary. An OPTIONAL additive field therefore does
  not need capability negotiation — but it does need this to stay true: nothing may
  resolve the worker from outside the bundle in a shipping configuration
  (`ONECAD_WORKER_PATH` is a development and test seam only). A field whose absence
  silently degrades CORRECTNESS rather than performance — such as
  [`checkpointFallbackReplay`](#72-regen) — relies on this property.
  Every release embeds a generated manifest containing the bundled binary SHA-256,
  protocol/worker/quantization/solver axes, and OCCT version/fingerprint. The app
  verifies the digest before spawn and every hello axis before the session becomes
  ready. Release resolution accepts only the executable-adjacent bundled sidecar.

---

## 14. Changelog

- **2026-12-24 — §7.7 `SaveCheckpoint` refuses a head that was written into
  (ONECAD-374).** A preview or range probe can loosen vertex tolerances of the head by
  millimetres, and automatic checkpoints handed that to the next plan. Checkpoints now
  have shapes of their own, and a head that no longer is what its plan published
  answers `OP_FAILED` instead of being kept. The app already skips a failed mint. No
  new code, key or capability. Behaviour: CTest `checkpoint_shapes` and
  `crates/onecad-app/tests/automatic_checkpoints.rs`.

- **2026-12-22 — §9 FeaturePattern producer-binding causes and context are typed in
  Rust (ONECAD-30).** No wire change: the worker already emitted `unknown-origin`,
  `ambiguous-origin`, `ownership-mismatch` and `instance` / `sourceRecordId` /
  `inputIndex`. Rust read the tokens as `unknown` and dropped the three keys; it now
  keeps both. Repair state is stored in the document, so
  `docs/format-compatibility.md` records what an older build does with such a file.
  Fixture: `protocol/fixtures/feature_pattern_unknown_origin.ndjson` (CTest
  `canonical_feature_pattern_unknown_origin`). Cross-track review pending.

- **2026-12-22 — §7.7 `SaveCheckpoint` gains OPTIONAL `retainSteps` and a worker cap
  (ONECAD-374).** Additive request key. The worker kept a full head per distinct saved
  step until the session closed, while Rust's ladder keeps at most 5. It now erases
  the steps Rust no longer offers, and holds at most 8 for a caller that sends no
  list. Result shape, `protocolVersion` 1 and all policy axes unchanged; no new
  capability, since either side tolerates the other without the key. Fixture:
  `protocol/fixtures/save_checkpoint_retain.ndjson` (CTest
  `canonical_save_checkpoint_retain`); behaviour: CTest `wp6_checkpoint` and
  `crates/onecad-app/tests/checkpoints/retention.rs`. When to save, and byte budgets,
  are not part of this change. Cross-track review pending.

- **2026-12-22 — §7.3 Shell: measured opening facts named in the refusal message**
  (**text-only, no wire change, no fixture bump**). ONECAD-243/244. The
  construction-failure, unchanged-body and `GEOMETRY_INVALID` publication refusals
  of Shell append what was measured about the opening: crossed by a hole, or
  tangent-continuous to a kept face. Only a planar opening beside a tangent rounded
  face is stated as unsupported; the previous advice to try another thickness was
  wrong there. No new `code`, `reasonCode` or diagnostic field. The §7.3 through-hole
  limitation is corrected: it depends on thickness. Evidence on the pinned OCCT
  (Linux x86-64): CTest `shell_named_refusals` and
  `crates/onecad-app/tests/shell_suppressed_upstream.rs` (residuals MC-R12, MC-R16).
  Cross-track review pending.

- **2026-12-16 — §7.5 `ResolveRefs` gains OPTIONAL `editContext` (ONECAD-537).**
  Additive request key `editContext: {"postUpstreamEdit": true}`, gated by the new
  hello capability `resolveRefs.editContext`: the worker applies the §10
  edit-scoped descriptor-tie veto to every ref of the request (`LadderEditContext`
  `post_upstream_edit`), so a congruent twin the stored anchor would separate is
  `needsRepair` `ambiguous`; the direct-hit `unchanged` and certified-source lanes
  are untouched. A present malformed value is `PROTOCOL_ERROR` (fail closed —
  unlike `ExecutePlan.editedFrom`); absent or `false` is byte-identical to before.
  Rust sends it for persisted element entries whose `anchorStale` flag is set
  (document element index, additive; set per body when a published head does not
  prove the entry's body unchanged — an appended transform, fillet or cut, its undo
  or redo, a rollback, an edit of a record it is built from — or when that cannot be
  determined (ONECAD-542); cleared only by fresh evidence) — the post-publish persisted-id
  rebind and the WP-P projection-source rebind — and for every repair-dialog dry-run
  ref whose own anchor is not proven fresh (ONECAD-543; §7.5 has the rule), splitting
  a mixed batch into a context-free and a context-bearing request, and never sends
  such a ref to a worker without the capability. §7.2 text corrected: open, recovery,
  restart and new-STEP-document replays are `RevertToEnd` and claim nothing of their
  own, but carry the floor of an edit no accepted publish has covered; and
  `checkpointFallbackReplay` gates the v5 clean-replay reinforcement, since the
  anchor-exact carve-out both paragraphs described was removed by resolverVersion 6.
  `protocolVersion` 1 and `resolverVersion` 6 unchanged (no scoring or threshold
  change). Fixture bump: `protocol/fixtures/resolve_refs_edit_context.ndjson`
  (CTest `canonical_resolve_refs_edit_context`; real-worker Rust replay and the
  behaviour tests in
  `crates/onecad-app/tests/reference_lifecycle/edit_context.rs`).
  An op input that was never accepted on the history below it is resolved under the
  veto on every replay: Rust lowers `editedFrom` for it and persists `refusedInputs`
  on its record (§7.2); neither changes a wire shape or the worker. Cross-track review of the `editContext` change recorded
  2026-12-22: a schema-conformance review of the SCHEMA text, the Rust and C++ sides
  and the fixture in both lanes (accept, minor findings) and an adversarial review
  (fix-required, two major findings). A second round of independent reviews covered
  the changes made in response, a first form of the op-input rule included, and
  returned fix-required. A third independent review, also 2026-12-22, covered the
  second form of the op-input rule, which listed the outdated inputs; it returned
  fix-required (two major and three minor findings, each a sequence of edits the list
  missed) and proposed to keep the accepted inputs instead. A fourth independent
  review, also 2026-12-22, covered the first form of that accepted-inputs rule and
  returned fix-required (four major and one minor finding: picks on a head without a
  Move of their history or with one too many, a question no answer settled after a
  suppression, an undo below a mated component, an inserted project, an unused
  variable). A separate review accepted the fixtures with one minor finding, the
  incomplete refusal in this fixture; it is now pinned in full. The rule as now written
  in §7.2 answers the fourth review, was made after it, and no review covers it yet.

- **2026-12-16 — §7.3 FeaturePattern instance displacement bound (ONECAD-538).**
  Additive refusal. A layout that displaces any instance more than `1e9` mm (or
  by a non-finite amount) is refused before execution as `OP_FAILED` with
  `reasonCode` `FEATURE_PATTERN_EXTENT_OUT_OF_RANGE`; previously a Linear
  spacing of 1.5e308 SIGSEGV'd the worker in `GC_MakeSegment`, and instances
  displaced between `1e9` and at least `1e12` mm published (`1e15` already
  failed). The sketch face builder also refuses a straight segment whose 3D
  endpoints coincide or are not finite instead of handing them to OCCT, so a
  sketch placed directly at such an origin fails instead of crashing. Wire shapes and Rust unchanged; pinned by
  CTest `feature_pattern_extent`.

- **2026-11-04 — Extrude generator slots and `descriptor.generatorSlot`.**
  Additive. §7.3 Extrude records Generator-scoped slots (`side:<entityId>`,
  `cap:0|+|-`, `edge:<a>|<b>`) in the topology-owner ledger for V2/V3 profiles;
  §7.5 `AcquireElementIds` stamps `descriptor.generatorSlot {recordId, slot}`;
  §10 narrows by it behind the provenance gate, so congruent twin edges bind to
  their own profile edge after an upstream sketch edit. FeaturePattern rewrites
  a selected producer's `recordId` to the instance virtual opId and ERASES the
  member when the producer is not selected. Legacy refs and profiles are
  unchanged and older workers ignore the member (they fail closed to NeedsRepair
  where a newer worker binds); `resolverVersion` stays `6` (no scoring or
  threshold change; a generator-narrowed pool of one candidate is not subject to
  the post-edit anchor veto, which needs ≥ 2 admitted candidates). Slots are kept
  unique per body (a split clears them), a root with several images passes
  its slot to none, and narrowing applies only while every live holder of the
  slot is pristine (a Modified-but-intact edge loses the benefit, fail-safe). Wire and Rust unchanged; new fixture
  `extrude_generator_slot.ndjson` runs as CTest
  `canonical_extrude_generator_slot` with a real-worker Rust replay in
  `crates/onecad-app/tests/topology_rebind.rs`
  (`generator_slot_*` prove the behaviour). Cross-track sign-off (worker + Rust
  + orchestrator; protocol-auditor, adversarial-reviewer): recorded 2026-11-04.

- **2026-11-01 — `PlaceComponent`/`DetachComponent` generators `iso4032` (hex
  nut) and `iso7089` (plain washer) registered.** §7.3 `generator` sources: the
  registered set grows from `iso4762` to `iso4032`, `iso4762`, `iso7089`, each at
  `generatorVersion` 1 (the version pin applies to the new ids identically).
  Both take the `thread` free param (M2..M12, default `M6`) and ignore `length` /
  `thread_detail`; a nut/washer occupies z ∈ [0, thickness] with its bearing
  face at z = 0. `iso4762` output is unchanged. No wire shape, `protocolVersion`
  or fingerprint change — a worker that predates the ids answers an unregistered
  `generatorId` with the existing `OP_FAILED`. Fixtures:
  `protocol/fixtures/place_component_iso4032.ndjson`,
  `place_component_iso7089.ndjson` (harness `canonical_place_component_iso4032`,
  `canonical_place_component_iso7089`).

- **2026-11-01 — §7.6 `PreviewOp` result gains OPTIONAL `matePlacement`.**
  Additive result key, emitted iff a `PlaceComponent` candidate's mate resolved
  (moved or not; same shape as §7.2 `planStep.matePlacement`, which stays "only
  when moved"), so a Copy
  placement can commit a `DetachComponent` at the exact snapped transform.
  `protocolVersion`, fingerprint and hello capabilities unchanged (§4: readers
  ignore unknown keys); every other preview is byte-identical. Fixture bump:
  `protocol/fixtures/preview_component_mate_placement.ndjson` (harness
  `canonical_preview_component_mate_placement`; presence on a mated-unmoved preview is
  fixture leg 3; absence on an unmated preview is
  asserted by the Rust real-worker test, the harness matcher being subset-only).

- **2026-11-01 — Component generator version pin enforced; stale component
  text corrected; embedded/detach fixtures.** §7.3 `PlaceComponent`/
  `DetachComponent` `generator` sources: the worker now refuses an absent or
  unsupported `generatorVersion` with recoverable `UNSUPPORTED` before building
  (`iso4762` supports `1`; no existing fixture or test sent another value).
  Doc-only corrections: the registered generator set is `iso4762` only (the
  ten-family list was stale since `SEED_VERSION` 4), and `componentRevision`
  drift is app-layer instance status, not a regen-time library re-check or
  `NeedsRepair`. `protocolVersion`, wire shapes and fingerprint unchanged.
  Fixture bump: `place_component_generator_version_refusal.ndjson`,
  `place_component_embedded.ndjson`, `detach_component.ndjson` (C++
  `canonical_place_component_generator_version_refusal` /
  `canonical_place_component_embedded` / `canonical_detach_component`; the Rust
  parse lane enumerates the directory).

- **2026-10-21 — §7.6 `PreviewPlan`, a non-publishing full-replay edit preview
  (ONECAD-369).** Additive kernel-lane verb, advertised by the new hello capability
  `"plan.preview"`; `protocolVersion` stays `1`. It replays an `ExecutePlan`-shaped
  op list from an empty base at the Tier A validation tier, streams the unchanged
  §7.2 `planStep` events, and ends with `planPreviewed` (`bodies` = the candidate
  body set, `meshes` = the bodies whose B-rep differs from the head). It never
  fences-and-clones, prepares, accepts or discards, so the head, `hasScratch` and
  `hasRestoredBase` are unchanged after every terminal. §8: the STALE row gains
  `PreviewPlan` (snapshot OR epoch mismatch), the `PROTOCOL_ERROR` sub-case exempts
  its epoch mismatch, and the wedge deadline list gives it `ExecutePlan`'s 180 s.
  New ignorable reasonCodes `PREVIEW_MESH_BUDGET_EXCEEDED` / `PREVIEW_TESSELLATE_FAILED`
  ride the existing `UNSUPPORTED` code. `PreviewOp` output is byte-identical (its
  mesh budget helper moved to `session/PreviewMesh.*`). OCCT fingerprint and
  `kernelPolicyVersion` are unchanged (the fingerprint seed is the OCCT build
  identity, not the capability list). Fixture bump: `protocol/fixtures/preview_plan.ndjson`
  (C++ `canonical_preview_plan`, Rust replay in `crates/onecad-app/tests/edit_preview.rs`).
  Worker + Rust evidence recorded 2026-10-21 (macOS arm64 only): C++
  `canonical_preview_plan` and `preview_plan` ctest and Rust
  `canonical_preview_plan_fixture_replays_on_real_worker` pass against the same
  worker build; the fixture pins the epoch-stale `detail.workerEpoch` and the
  missing-`expectedSnapshotId` / unknown-`lod` `PROTOCOL_ERROR` rounds with an
  unchanged head after them; hello `occt.fingerprint` is `0a6a1dce34181289`, the
  same as the pre-change worker. Linux is NOT checked here (seed unchanged; the
  CI selftest grep owns it). Integrated with ONECAD-361/362 at `bb393e8`; the
  `op.boolean.tools` gate also applies to `PreviewPlan`. Cross-track sign-off
  (worker + Rust + orchestrator; protocol-auditor): recorded 2026-10-21. *Reason:* re-editing a feature must preview
  the edited feature AND its dependents without applying the edit over the
  feature's own old output, and without competing with regen for the single
  scratch / restored-base slot.

- **2026-10-21 — §7.3 Boolean multiple / retained tools (ONECAD-362).** Boolean
  gains a canonical dual encoding: legacy `toolBodyId` (one consumed tool,
  byte-identical) and array `toolBodyIds` (1..=32 distinct tools, none the target)
  with optional `keepTools:true`. Intersect is common to ALL tools; Union/Cut run one
  builder over the tool group. Array-form Union/Cut refuse a non-contributing tool
  whole-op (`BOOLEAN_TOOL_NO_EFFECT`; a face image shared with the target or with
  another tool is no contribution, so coplanar-nested and duplicate tools refuse)
  and array-form Union refuses any result solid without target material
  (`BOOLEAN_DISJOINT_RESULT` + `disjointToolBodyIds`), both from the single
  builder's history. Retained tools emit no lifecycle event and the kernel runs on
  their copies. An explicit `null` tool-set key is a structural error.
  Hello capability `op.boolean.tools`; Rust refuses an array-form plan or preview
  without it. An old worker refuses the array form `REF_UNRESOLVED` (absent
  `toolBodyId`); an old app refuses to open such a document. `protocolVersion`
  stays 1 (lockstep §13 + shape fence); `kernelPolicyVersion` stays 1 and the OCCT
  fingerprint `0a6a1dce34181289` is unchanged — the legacy path issues the identical
  OCCT call sequence. Fixtures: `boolean_multi_tool.ndjson`,
  `boolean_tools_refusal.ndjson` (legacy fixtures unchanged; Rust replays both on
  the real worker in `crates/onecad-app/tests/boolean_multi_tool.rs`). The Rust
  array-form gate covers `ExecutePlan`, `PreviewOp` and `PreviewPlan`. Both
  readers refuse `toolBodyIds:[targetBodyId]` (app: load error; worker:
  `OP_FAILED`). Integrated with ONECAD-361/369 at `bb393e8`. Cross-track sign-off
  (worker + Rust + orchestrator; protocol-auditor): recorded 2026-10-21.

- **2026-10-21 — §7.3 Hole ordered multi-point placement, `resultPolicyVersion: 3`
  (ONECAD-361).** Adds `points: [{id, at}]` (1..=64, shared host face, shared
  params), the V3 preflight reasonCodes (`HOLE_POINTS_REQUIRE_V3`,
  `HOLE_POINTS_MALFORMED`, `HOLE_POINTS_COUNT`, `HOLE_POINT_ID_DUPLICATE`,
  `HOLE_POINT_MISMATCH`, `HOLE_POINT_UNPROJECTABLE`, `HOLE_POINT_OFF_FACE`,
  `HOLE_POINT_OUTSIDE_FACE`, `HOLE_POINTS_COINCIDENT`, `HOLE_POINTS_OVERLAP`,
  `HOLE_TOOL_FAILED`; all under `OP_FAILED`, §8 unchanged), one compound cut
  with one `modified` event, per-point ledger slots, `AcquireElementIds`
  `descriptor.originSlot` (§7.5), the slot-narrowed descriptor stage (§10;
  generic input resolution and `ResolveRefs` only, joint assignment kept),
  FeaturePattern point transform, and Hello capability `op.hole.points`. Legacy and V2 bytes
  are unchanged (`points` is skip-serialized, no migration, planner hash and
  existing fixtures unchanged; `hole_threaded.ndjson` untouched). Old workers
  refuse V3 by name; old Rust opens V3 (`point` is present), round-trips
  `points` through its flattened `Extra`, and refuses to re-author it. No Rust
  dispatch gate. OCCT fingerprint `0a6a1dce34181289` and `kernelPolicyVersion`
  1 are unchanged (capabilities are not part of the seed); no policy axis
  moves. `resolverVersion` stays `6`: slot narrowing applies only to refs that
  carry the new `originSlot` member, so every existing ref scores and binds
  exactly as before. New fixture `hole_points.ndjson` runs as CTest
  `canonical_hole_points`; its Rust lane is parse-only (`onecad-protocol`
  messages.rs) plus the real-worker `crates/onecad-app/tests/hole_points.rs`.
  Known gap, narrowed by ONECAD-369: `PreviewOp` carries no `editedFrom`, so a
  single-op preview may bind an anchor-decided ref that the commit refuses
  post-edit. `PreviewPlan` (§7.6) forwards the commit's `editedFrom` and does
  not have the gap. Refs carrying `originSlot` are narrowed the same way on
  every path. Rust replays `hole_points.ndjson` on the real worker
  (`crates/onecad-app/tests/hole_points.rs`). Integrated with ONECAD-362/369 at
  `bb393e8`. Cross-track sign-off (worker + Rust + orchestrator; protocol-auditor):
  recorded 2026-10-21.

- **2026-10-20 — §7.4 stable solver parameter ordering, solver policy 4 (ONECAD-305).**
  PlaneGCS subsystem columns and dual-priority parameter unions retain declared
  semantic order rather than storage-address order. Reduced aliases initialize
  each solver value once from its canonical representative, avoiding an
  address-dependent last writer when coincident coordinates differ by roundoff.
  DogLeg, its linear solver, convergence budgets and constraint semantics remain
  unchanged. The same-build replay regression retains both the free Arc and a
  constrained control; cross-host tolerance and a preferred displacement policy
  for underconstrained edits remain separate contracts. `solverPolicyVersion`
  advances from `3` to `4`, invalidating prior cached solver-policy artifacts;
  the application rejects a mismatched worker. OCCT fingerprint and the other
  policy axes are unchanged.

- **2026-10-19 — §7.4 Begin corrections for every drag kind (ONECAD-239/289),
  additive.** `BeginGesture` now returns the optional `positions`/`curves`
  correction channels for `arcEnd`, `radius` and `entityBody`, not only `point`.
  `pointOffset` stays Point-only. Older consumers ignore the members; an absent
  member still means `{}`. Solver mathematics and End semantics are unchanged.

- **2026-10-19 — §7.3/§7.4 explicit endpoint tangency (ONECAD-18).** Adds the
  distinct 21st kind `TangentAtPoint`, required owner-aligned Start/End roles,
  direct structural weld validation, one fixed-branch angular equation and a
  local radians residual gate. The required Hello capability is
  `constraint.tangentAtPoint`; absent support refuses before dispatch. Legacy
  Tangent semantics/bytes and solver policy 3 remain unchanged. New replay
  `sketch_tangent_endpoint.ndjson` covers T1 rank 9→8→7→6 with Radius, T5 equal-cap
  rank 9→8→7→6→5, welded endpoint drag and missing-weld/missing-role refusal.
  Scalar edits/history/persistence retain the authored constraint IDs and roles;
  this addition does not establish Fillet/Slot native authoring qualification.

- **2026-10-19 — §7.3 shared curve-center identity, solver policy 3 (ONECAD-251).**
  Circle, Arc, and Ellipse bind a present `centerRef` to its authored Point
  instead of minting a second center. Invalid references fail closed; legacy
  inline-only entities remain supported. Free typed circles report 3 DOF, arcs
  5, and ellipses 5 (existing naive solver policy for ellipses). Policy 2 workers
  are rejected by the application, and older checkpoint/cache solver axes force
  replay. OCW1 and OCCT fingerprint axes remain unchanged.

- **2026-10-05 — §7.4/§7.7/§3 sketch exact truth, solver policy 2
  (ONECAD-13/14/15; consolidated).** (1) ONECAD-13, additive: successful
  `SketchUpsert` solves publish all changed point coordinates and Circle/Arc
  scalars as `positions`/`curves`; failed solves omit corrections. Rust adopts them
  as one undo entry on entry and finish (not on begin-gesture or region queries),
  fenced by solver-lane and worker epoch. Fixture:
  `sketch_upsert_writeback.ndjson`. (2) ONECAD-14: **`solverPolicyVersion` 1 -> 2**
  (hello fixture `hello.ndjson` now pins 2; checkpoint envelopes and mesh-cache
  manifests record it). Typed exact truth with retained pose, local physical
  residual budgets, released-End diagnosis, new additive `reasons`/`unassessed`/
  `violations`/`normalizedMaxResidual`, and new `reasonCode`s
  `residualViolation`, `rankConflict`, `unassessedConstraint`,
  `numericallyUnresolved`, `branchBoundary`, `internalCouplingFailure` with diagnostics `stage: "sketchSolve"`.
  Successful `SketchUpsert` and `EndGesture` results now always carry
  `diagnostics`. Classification changes: `BeginGesture` on a Conflicting/unassessed/failed sketch
  is now REFUSED (`OP_FAILED`, no gesture installed; later `SolveDrag`/`EndGesture`
  answer `REF_UNRESOLVED`) where it formerly opened a gesture; this flips
  `sketch_solve_residual.ndjson` (old round 4 replaced by the refusal) and
  `worker/tests/fixtures/sketch_conflicting.ndjson`. Extrude/Revolve profile and
  Revolve axis sketches refuse non-admissible exact truth with these diagnostics.
  Fixtures: `sketch_exact_truth.ndjson`, `sketch_solve_residual.ndjson`.
  (3) ONECAD-15: `Angle.value` is radians on the wire (worker bug fix; legacy
  `angleDeg`/`angle` aliases stay degrees), Point-only structural scalar isolation,
  solved grab offsets, path-aware Angle branch refusals (`branchBoundary`), full
  pre-request scalar rollback, explicit scratch cancellation over EndGesture.
  Fixture: `sketch_point_drag_truth.ndjson` (axis-locked branch refusal,
  clearance-path acceptance). (4) `SaveCheckpoint` `artifacts[].envelope`
  (seven axes) is REQUIRED; Rust refuses without it; §7.7 example corrected to the
  emitted shape; fixture `restore_checkpoint_base.ndjson` now asserts it.
  `protocolVersion`/`kernelPolicyVersion` remain 1; fingerprint remains
  `0a6a1dce34181289`. Cross-track sign-off recorded 2026-10-14 — protocol-auditor:
  schema-vs-code review (read-only), `SIGN-OFF READY: yes` after every filed change
  was applied; worker + Rust gates re-verified by the orchestrator (ctest 206/206,
  `ONECAD_REQUIRE_WORKER=1 cargo test --workspace` 1719 passed / 0 failed / 0 ignored).

`protocolVersion` stays **1** for all entries below — these are pre-implementation
contract refinements (no worker has shipped against the prior text), so they are
edits to version 1 rather than a version bump. They still fall under the
[§13](#13-versioningchange-policy) change policy (fixture bump + cross-track
sign-off) once fixtures exist.

- **2026-09-15 — §7.6 ADDITIVE `ProjectFaceBoundary` result `exact.anchor`; §7.2
  `SKETCH_HOST_UNTRACKED` REMOVED; §7.3/§9 the sketch-host seat and failure policy
  restated.** (UX review 2026-09-14 WP-1b; same design
  `docs/design/astra/sketch-host-face-transport.md`.) ADDITIVE, so
  `kernelPolicyVersion` stays **1** and worker fingerprint `0a6a1dce34181289` is
  unchanged; a caller that ignores the new key sees byte-identical behaviour.

  1. **§7.6 `exact.anchor`** — a point the kernel classified `IN`/`ON` the seed
     face, for a caller freezing a §10 anchor. `exact.origin` is the plane
     LOCATION and is NOT such a point: on an imported STEP cap it sat 215 mm from
     its own face, contributing 0 to the ladder's `anchor` feature, so the correct
     and unambiguous host bound at **0.75** against the 0.85 auto-bind gate — and
     re-picking re-froze the same location, which made any halt built on it
     permanent. With the on-face anchor the same case scores **1.00**
     (`src-tauri/tests/step_import_gate.rs` PHASE 4, measured both ways).
  2. **§7.2 `SKETCH_HOST_UNTRACKED` removed.** It was the info-only escape that
     shortfall made necessary. EVERY unresolvable `hostFace` now raises the
     ladder's own §9 item from `<opId>.input0` — `no-candidates` when the body is
     absent, `ambiguous` / `low-confidence` with its ranked candidates when the
     resolver could not pick the face out — the step becomes `needsRepair`, and the
     plan stops at `m−1`. Recorded behaviour change for a LEGACY record whose
     anchor is the face's plane location and lies off the face: it now reports
     `sketchSeatOffFace` rather than seating silently. Re-picking the face freezes
     an on-face anchor and clears it.
  3. **§7.3 seat witness: no exemption.** The "an anchor coinciding with the frozen
     origin is not a witness" carve-out is gone with the reason for it; an ABSENT
     anchor is `sketchSeatUnmeasurable`, as §9 already said.
  4. **§7.3 `frameTransportVersion` is a DEFAULT, not a stamp.** A record carrying
     its own version reaches the worker unchanged, and the worker compares at the
     value's own width (an oversized integer refuses by name instead of wrapping).
  5. **§7.2 `sketchPlacement` parses strictly** (entry above, item 3) and **§7.3's
     `εV` gains the representation floor** (entry above, item 5).

  Fixtures: `project_to_sketch_plane.ndjson` round L pins `exact.origin` /
  `exact.normal` / `exact.anchor` — different points for the same face.

- **2026-09-15 — §7.3 ADDITIVE `Sketch.hostFace` + `frameTransportVersion`; §7.2
  ADDITIVE `planStep.sketchPlacement` + three `info` codes; §7.3 the shared Cut
  effect policy; §9 five op-built `sketch*` reasons.** (UX review 2026-09-14
  WP-1 / B1; design `docs/design/astra/sketch-host-face-transport.md`.)
  Every shape is ADDITIVE and `kernelPolicyVersion` stays **1** — worker fingerprint
  `0a6a1dce34181289` is unchanged. A document that carries no face-hosted sketch
  and no subtracting Cut is byte-identical on the wire.

  1. **[§7.3](#73-op-payload-schemas-vertical-slice) `Sketch.hostFace`** — the host
     FACE a face-attached sketch stands on, as the same typed semantic reference
     Extrude's `targetFace` uses. It is NOT an `inputs[]` entry (the
     `PlaceComponent.mate.target` rule): the `Sketch` step resolves it itself,
     because the generic input pre-flight would both zero the plan's bodies on an
     unresolved host and skip the op that materialises the sketch. This NARROWS the
     2026-07-26 entry's "the attachment is core-owned and never crosses the wire":
     the DATUM attachment still does not, the host FACE now does. Rust previously
     stripped the key (`wire.rs::strip_sketch_host_face`); it no longer does, and
     the golden that pinned the strip is inverted deliberately.
     `frameTransportVersion` (optional, default `1`) names the transport policy;
     an unimplemented value is refused as §8 `UNSUPPORTED` rather than re-seated
     under a different rule.
  2. **Plane re-seating, not rigid following.** The worker resolves the host at the
     `Sketch` step (tracked rung, then the §10 descriptor stage, under a gate
     STRICTER than the ladder's own: `score ≥ 0.85` AND `margin ≥ 0.10`, so the
     anchor-decided binds §10 admits below margin are refused as `ambiguous`), then
     projects the authored origin onto the resolved plane along `n₁` and
     Gram-Schmidts the authored X axis against `n₁`. Every stored `(u,v)` is
     carried verbatim, so region ids do not move. The transport is recomputed from
     the AUTHORED frame on every regen and is a fixed point when nothing moved; it
     is never seeded from the previously published frame. A spin about the face's
     own normal is UNDETECTABLE from plane inputs and is therefore `F₁ = F₀` by
     definition — a stated limit, not an omission.
  3. **[§7.2](#72-regen--executeplan) `planStep.sketchPlacement`** — present only
     when the host resolved AND the re-seated frame differs from the authored one,
     compared EXACTLY with no deadband (a deadband would leave a sketch behind on a
     sub-epsilon plane displacement). Rust adopts `plane` as DERIVED document state
     (`Sketch.resolved_plane`) and never into the record's `plane`, which stays the
     authored frame — so no planner or prefix hash moves, nothing enters the undo
     stack, and undoing the host edit restores the authored frame with no stale
     intermediate. `Superseded` discards it. The two `info` diagnostics
     `SKETCH_HOST_RESEATED` / `SKETCH_HOST_NORMAL_REVERSED` (`stage:"sketch"`) are
     WORKER-emitted, deliberately unlike the Rust-side `MATE_AXIS_ADOPTED`
     precedent: the worker alone knows the frame moved. Those two are the ONLY
     sketch-host diagnostics; an unresolvable host raises its §9 item instead. A
     MALFORMED `sketchPlacement` is a malformed `planStep` (`PROTOCOL_ERROR`,
     discarded whole), never degraded to "absent" — the worker has already
     materialised the transported frame into the step it executed, so silently
     reading it as the authored plane would leave the two ends of the wire
     describing different geometry for the same regen. The basis is validated on
     arrival: finite, unit and orthogonal within `1e−9`, and right-handed.
  4. **[§9](#9-needsrepair-payload) five op-built `sketch*` reasons** —
     `sketchHostNonPlanar`, `sketchSeatOffFace`, `sketchSeatUnmeasurable`,
     `sketchFrameIllConditioned`, `sketchFrameInvalid`, all at
     `refId "<opId>.input0"`. Unlike the two mate reasons they ride a step that
     publishes no geometry, so the step is `needsRepair` and the plan stops at
     `m−1`; the sketch stays in the document at its AUTHORED frame and the
     downstream features halt deterministically instead of cutting at a guessed
     plane. The seat witness is the transported frozen ANCHOR, not the plane
     origin, because an unchanged annular face legitimately places its origin in
     its own central hole. There is no exemption for an anchor that coincides with
     the origin: with §7.6 `exact.anchor` the frozen anchor is a point the kernel
     classified on the face, so `OUT` is the honest verdict and a re-pick clears it.

     **Every unresolvable host halts, 2026-09-15.** A confidence shortfall raises
     the ladder's own token (`ambiguous` / `low-confidence`) with its ranked
     candidates from the same slot. That became honest only with the on-face anchor:
     a sketch on an imported STEP body's cap resolved to the right face at margin
     0.20 but scored **0.75** while the frozen anchor was the face's plane LOCATION
     (routinely far outside its own face), and re-picking re-froze the same miss.
     With `exact.anchor` the same case scores **1.00**
     (`src-tauri/tests/step_import_gate.rs` PHASE 4).
  5. **[§7.3](#73-op-payload-schemas-vertical-slice) Cut effect policy** —
     `CUT_NO_EFFECT` / `CUT_VOLUME_INCREASED` / `CUT_VOLUME_UNMEASURABLE`
     (`stage:"publish"`, evidence `{volumeBefore, volumeAfter, toleranceMm3,
     relErrBefore, relErrAfter}`) on EVERY subtracting tail — Extrude `Cut`,
     Revolve `Cut`, Boolean `Cut` — symmetric with the existing Add-disjoint
     refusal. `εV = a³ + U + κ·ulp(max(|V_before|, |V_after|))` with `κ = 8`: `a³` is
     the semantic floor, `U = Σ e·|V̂|/(1−e)` the measurement bound
     `BRepGProp::VolumeProperties` actually reports rather than an assumed one, and
     the ULP term the REPRESENTATION floor — at `V = 1e9 mm³` consecutive binary64
     values are `2^(29−52) ≈ 1.19e−7 mm³` apart, a hundred times `a³`, and an
     imprint changes the topology so the two integrations can land a few ULP apart
     with nothing removed. A relative error `e ≥ 1` bounds nothing and refuses as
     `CUT_VOLUME_UNMEASURABLE`.
     Catalogued in the §7.3 op prose and NOT in the §8 table, which stays 1:1 with
     `evaluate_publication_policy`. A refused step emits no `planStep`, so the
     diagnostic rides `perStepResults[].diagnostics` and `error.detail.diagnostics`.
     Recorded behaviour change: a Cut that previously "succeeded" while removing
     nothing now fails by name — `worker/tests/test_revolve_boolean_modes.cpp`'s
     `revolve-cut-miss` case flips to assert the refusal (plan decision A-3), and
     `test_preview_op.cpp`'s Cut fixture was moved onto a profile that genuinely
     overlaps its target (it had been asserting "Cut ACTUALLY subtracts" over a
     boolean that removed exactly zero).

  Cross-track fixture: `protocol/fixtures/sketch_host_face_reseat.ndjson`
  (`canonical_sketch_host_face_reseat`). Numbers:
  `worker/tests/test_sketch_host_reseat.cpp`. Rust: `src-tauri/tests/sketch_on_face.rs`.

- **2026-09-13 — §9 FeaturePattern repair-item extras documented; `ladderFailed` kept closed.**
  [§9](#9-needsrepair-payload) Records the wire surface the worker has emitted since
  FeaturePattern landed: `instance` / `sourceRecordId` / `inputIndex` on
  producer-binding repairs, the pre-instantiation `refId` form
  `<sourceRecordId>.input<N>`, and the tolerated `reason` tokens `unknown-origin`,
  `ambiguous-origin`, `ownership-mismatch`. Correction on the worker side only: the
  `ownership-mismatch` item used to emit `ladderFailed: "identity"`, outside the
  closed `history | descriptor` enum, which the Rust reader rejects as a whole
  `planStep` — it now emits `"descriptor"` (the op-built precedent). No envelope, no
  new field, no Rust or TS change; `fixtures/feature_pattern_repair.ndjson` now pins
  the complete item shape instead of a subset matcher.
- **2026-09-09 — SketchRegions refusal diagnostics (kernel-hardening WP-S1).**
  [§7.4](#74-sketch-solver-lane) `SketchRegions` gains an ADDITIVE, OPTIONAL,
  omission-legal `diagnostics` array on the success path (the same bounded §7.2
  shape), and its refusals now carry `detail.diagnostics[].reasonCode` with
  `evidence.entityIds` on an unchanged `OP_FAILED` envelope. FIVE reason codes, a
  closed set: `SKETCH_PROFILE_OVERLAPPING_CURVES`,
  `SKETCH_PROFILE_DISCONTINUOUS`, `SKETCH_PROFILE_LIMIT_EXCEEDED`,
  `SKETCH_PROFILE_REFINEMENT_FAILED` and `SKETCH_PROFILE_GRAPH_BUILD_FAILED`, scoped to
  the loop-detector refusal surface; the solver lane's own refusals carry none, and
  `reasonCode` stays OPTIONAL as §7.2 defines it. `entityIds` are WIRE entity ids and
  MUST go through the same internal→wire `mapBaseEdge` seam the advisory warnings use —
  a raw internal or fragment id would look right and resolve to nothing — with a pair
  ordered ascending by source index; a producer that cannot map one omits the field.
  Every refusal entry also carries the three fields §7.2 makes required (`severity`,
  `code`, `message`) plus `stage: "profile"`, because a reader drops an entry missing
  any of them. Cancellation gets NO code: it is unreachable for this verb at this build
  (the solver lane does not plumb the cancel token into the detector) and the Rust
  `Cancelled` error has no field to carry diagnostics.
  The §7.3 `SKETCH_ENTITY_DEGENERATE` row is corrected: it previously stated that
  `SketchRegions` has no diagnostics channel, which was true and is no longer.
  *Reason:* measured on a real user session (`logs/dev.jsonl`, 2026-09-09 17:30) —
  a hand-drawn profile was refused with *"profile has overlapping or coincident
  analytic curves"* and the message named neither offending entity, so the user had
  nothing to act on. `worker/src/loop/LoopDetector.cpp` carried **14**
  non-cancellation bare-string refusal sites (20 `errorMessage =` assignments less the
  5 cancellation sites and one forward), none with a reason code or an entity, while
  both entity ids were already in scope at the refusal itself. *Explicitly NOT changed:* what the
  detector accepts. A red-first probe confirmed that two collinear segments meeting
  end-to-end (a polyline running straight through a vertex) are already handled
  correctly — `Geom2dAPI_InterCurveCurve` reports that contact as a point, so it
  collapses to one split and never reaches the overlap refusal. *No top-level
  `error.code` is added* — §8's taxonomy is closed and `messages.rs` has no
  catch-all arm, so a new code would fail the frame and force a worker restart.
  *Fixtures:* `protocol/fixtures/sketch_regions_diagnostics.ndjson`, executable by BOTH
  lanes — ctest `canonical_sketch_regions_diagnostics` (5 expectations matched against
  the real worker) and the Rust directory scan's strict parse
  (`ndjson_fixtures_parse_into_message_types`). Leg 1 pins the refusal's `reasonCode`
  and both WIRE entity ids in normative source order on an unchanged `OP_FAILED`
  envelope; leg 2 pins the advisory channel, where a degenerate entity is dropped and
  the region still publishes. `message` is deliberately unpinned — it is prose, and
  `reasonCode` is what a consumer routes on. The matcher was negative-controlled: a
  wrong `reasonCode` fails with `MISMATCH at error.detail.diagnostics.[0].reasonCode`. Cross-track sign-off recorded 2026-09-10 — protocol-auditor
  schema-vs-code review BEFORE the code (`approve_with_changes`, every filed change
  applied) and AFTER it (`approve_with_changes`, prose-only edits, no code change
  required); both tracks re-verified by the orchestrator on the main thread (ctest
  193/193, `ONECAD_REQUIRE_WORKER=1 cargo test --workspace` 97 targets / 1574 / 0 with
  0 skips, stdout hygiene clean).
  *Protocol audit before code:* `approve_with_changes` 2026-09-09, every filed change
  applied — the required-field omission, the `REF_UNRESOLVED` correction, the
  cancellation row dropped, the scope narrowed to the loop detector, the id-space
  mapping seam named, advisory survival stated, and the §7.2 bounds restated for the new
  carrier. The before-code audit named a Rust-side BLOCKER this hunk
  depended on — `document_runtime.rs`'s finish-sketch path flattened the engine error
  into a string and rebuilt it with an empty diagnostics vector, destroying every
  `reasonCode` and `entityIds` one frame after they were correctly parsed, on exactly
  the lane that motivated this change. **CLOSED:** `prefixed_engine_error`
  (`document_runtime.rs`, called from the finish-sketch path) prefixes the message per
  variant and preserves `diagnostics`; the real-worker regression test
  `src-tauri/tests/sketch_region_diagnostics.rs` asserts the reason code and both wire
  entity ids survive, and was measured RED (`got []`) against the old flattening.

- **2026-09-02 — Commit-tier validation (kernel-hardening WP-E).**
  [§7.2](#72-regen--executeplan): every publication of NEW geometry is validated
  at Tier B (`Extrude`/`Revolve` NewBody join the boolean results, `Fillet`,
  `Chamfer`, `Shell`, `OffsetFace`, `Gear` and non-generator `PlaceComponent`;
  isometries — `TransformBody`, unfused `MirrorBody`/Pattern children — and
  `generator` components stay Tier A by ruling; `ImportStep` stays on the import
  health policy — see §7.2), the self-interference pass is cancellable at every
  op-lane site (`Fillet`'s kernel-lane audit excepted, recorded), every boolean
  run against committed or head geometry is non-destructive,
  Boolean/Revolve-boolean/Hole gain Extrude's tolerance ceiling (the standalone
  Boolean budgets from the WORSE of its two inputs), the sliver width floor is
  1e-5 mm. Deferred: `HasWarnings()` diagnostics, a pre-BOP `fuzzyValue` clamp.
  [§7.3](#73-op-payload-schemas-vertical-slice) Revolve: a profile crossing its
  axis refuses `REVOLVE_PROFILE_CROSSES_AXIS`. *Reason:* the audit found every
  NewBody commit at Tier A, so a self-intersecting revolve or draft published with
  positive volume and failed only much later inside an unrelated fillet's input
  audit. *Fixtures:* new `protocol/fixtures/revolve_profile_crosses_axis.ndjson`
  (both lanes). No wire shape moves. Cross-track sign-off recorded 2026-09-02 — protocol-auditor: schema-vs-code review (read-only), `approve` after every filed change was applied; worker + Rust gates re-verified by the orchestrator (ctest and `cargo test --workspace` counts in the TODO.md § KERNEL HARDENING gate row).

- **2026-09-12 — resolverVersion 6: post-edit exact-anchor refusal.** [§10](#10-resolution-ladder)
  removes the post-upstream-edit anchor-exact carve-out. Descriptor ties now fail
  closed even when a candidate occupies the stale anchor; clean replay remains v5.
  [§9](#9-needsrepair-payload) `scoringVersion` moves 5 → 6.

- **2026-09-12 — resolverVersion 5: clean-replay anchor reinforcement.** [§10](#10-resolution-ladder)
  permits an exact, uniquely separated anchor to reinforce a descriptor-nonworse
  winner only on an ordinary clean replay. Post-upstream-edit and checkpoint-
  fallback decisions, shared anchors, descriptor-better rivals, the congruent-twin
  veto and the locked confidence thresholds remain unchanged. [§9](#9-needsrepair-payload)
  `scoringVersion` moves 4 → 5; Rust's checkpoint-policy axis remains 1.

- **2026-09-02 — resolverVersion 4: sidedness + relative anchor (kernel-hardening
  WP-A).** [§10](#10-resolution-ladder) adds the signed `outward` descriptor
  feature (additive `intent.descriptor.outward`, optional), measures the anchor to
  the candidate sub-shape, adds the anchor-decisive tie-break for descriptor-tied
  candidates, and drops cross-kind history images; [§9](#9-needsrepair-payload)
  `scoringVersion` moves 3 → 4 (Rust's `policyVersions.resolverVersion` stays 1); `ToEnd
  { from: 0 }` now CLAIMS `editedFrom: 0` (a base-sketch or variable edit is the
  edit class the veto exists for; a from-0 reopen stays resolvable because the true
  element is anchor-exact). *Reason:* measured on v3, a hole and a rim fillet on a
  100×100×5 plate were NeedsRepair at COMMIT — cap-side congruent twins were
  separable only by an anchor scaled to the body diagonal. *Fixtures:*
  `protocol/fixtures/resolve_refs.ndjson` (moved from the harness lane so the pin
  runs in BOTH lanes, §13) and `worker/tests/fixtures/executeplan_needsrepair.ndjson`
  (`scoringVersion` 3 → 4); the descriptor field is additive, so no shape moves.
  Cross-track sign-off recorded 2026-09-02 — protocol-auditor: schema-vs-code review (read-only), `approve` after every filed change was applied; worker + Rust gates re-verified by the orchestrator (ctest and `cargo test --workspace` counts in the TODO.md § KERNEL HARDENING gate row).

- **2026-09-02 — Boolean result policy + extrude construction (kernel-hardening
  WP-C / WP-D).** [§7.2](#72-regen--executeplan): a split is a Cut/Intersect
  outcome only. [§7.3](#73-op-payload-schemas-vertical-slice): (1) an `Add`/`Union`
  whose tool never touches the target is a NAMED recoverable refusal
  (`EXTRUDE_ADD_DISJOINT` / `BOOLEAN_DISJOINT_RESULT` / `REVOLVE_ADD_DISJOINT`) with
  the target intact — it used to publish as a split that DELETED the target's
  BodyId and every element tracked on it; (2) an Extrude/Revolve Cut or Intersect
  that leaves no material refuses (`EXTRUDE_EMPTY_RESULT` / `REVOLVE_EMPTY_RESULT`)
  instead of emitting a silent `deleted` (Boolean already refused
  `BOOLEAN_EMPTY_RESULT`); (3) a disconnected `MirrorBody` fuse is
  `MIRROR_DISJOINT_RESULT` (top-level `OP_FAILED`, still carrying the publication
  `reasonCode` + evidence) instead of a generic `GEOMETRY_INVALID`; (4) `Symmetric`
  and plain two-direction extrudes are ONE prism (6/12/8 box topology, no mid-plane
  seam); (5) `ThroughAll` + `NewBody` refuses `EXTRUDE_THROUGH_ALL_NO_TARGET` and
  `ThroughAll` + `Add` ends exactly at the target's far extent; (6) a negative
  two-direction leg refuses `EXTRUDE_TWO_DIRECTION_NEGATIVE_LEG`; (7) closed-manifold
  publication evidence is collected PER SOLID, so a Cut whose children touch along
  one edge is a legitimate split rather than `PUBLICATION_OPEN_MANIFOLD`. *Fixtures:*
  new `extrude_add_disjoint_refusal.ndjson`; `publication_refusal.ndjson` re-pinned
  to the named Mirror code (same `reasonCode`/evidence). *Reason:* the audit's
  red-first probe `worker/tests/test_extrude_boolean_modes.cpp` measured every one
  of these on the shipped kernel (target id destroyed by a missed Add, 10/20/12
  topology for a symmetric box, a 10⁵ mm ThroughAll prism, 4020.8 mm³ of overshoot
  material); `docs/qa/modeling-operation-contracts.json` already promised the
  refusals. Cross-track sign-off recorded 2026-09-02 — protocol-auditor: schema-vs-code review (read-only), `approve` after every filed change was applied; worker + Rust gates re-verified by the orchestrator (ctest and `cargo test --workspace` counts in the TODO.md § KERNEL HARDENING gate row).

- **2026-09-02 — §7.6 NEW read-only verb `ProjectToSketchPlane`** (WP-P; project
  body edges into the active sketch; cross-track sign-off recorded 2026-09-02).
  Given a sketch plane and a batch of picked edges or faces, it returns their
  projection as `Point`/`Line`/`Circle`/`Arc`/`Ellipse` in that plane's UV, each
  carrying its `sourceRef` and a `projectedHash`. Rust commits the entities as
  `referenceLocked` geometry pinned by `Fixed`, through the existing
  `projected_sketch_content` path, in ONE undoable transaction.
  **Snapshot-FENCED, unlike its model `ProjectFaceBoundary` and for the
  `PrepareOffsetFace` reason:** the answer is committed into a document sketch and
  its `projectedHash` becomes the baseline every later staleness check compares
  against, so a stale capture would write a baseline that can never afterwards be
  detected as wrong. §8's `STALE_PREVIEW` row gains this verb; the top-level code
  taxonomy does not grow.
  **The trimmed tilted arc is REFUSED BY NAME**, not approximated. The wire
  `Ellipse` has no angular extent (§7.3) and neither does the core model or the
  worker's `addEllipse`, so a partially-trimmed tilted circular edge has no exact
  form anywhere in the stack. Emitting a full ellipse was rejected because
  reference-locked geometry BOUNDS REGIONS: an extrude taken off it would cut a
  shape the model does not contain. A polyline was rejected on §7.6's own
  Exactness note — lossy and permanent. A `GeomAbs_Ellipse` SOURCE is refused for
  the same reason (its general projection needs a 2×2 decomposition and inherits
  the same trimmed problem); both become projections, with no fixture shape
  moving, when the wire gains an ellipse arc.
  The **edge-on** case is an ANSWER, not a refusal: a closed circular edge seen
  from a side-face sketch projects to a `Line` of length `2r` along `n_c × n_s`.
  Both curve thresholds are RADIUS-RELATIVE (`r·(1−|n_c·n_s|) ≤ radiusTolerance`
  parallel, `r·|n_c·n_s| ≤ pointMergeTolerance` edge-on) so the Line branch is the
  exact continuous limit of the Ellipse branch; an absolute epsilon would emit
  micron-thin sliver ellipses that neither the region detector nor `addEllipse`
  normalization can handle.
  **Refusals are per-SOURCE answers** (`ok:true`) in six values: `absent` |
  `kindMismatch` | `unsupportedCurve` | `trimmedTiltedArc` | `degenerate` |
  `faceNotPlanar`. This verb has no `present:false` — a batch has no single
  presence answer, so an unresolvable source refuses individually while the rest
  of the batch still projects. That is the deliberate deviation from
  `ProjectFaceBoundary`, which is single-target.
  `projectedHash` reuses `quantizationVersion = 1` verbatim (`llround(v / 1e-6)`,
  FNV-1a 64-bit, 16 hex chars per §2) rather than introducing an eighth,
  unversioned quantization axis. The 1e-6 grid is load-bearing twice: it matches
  the resolution ladder's own addressing grid, and it absorbs the libm difference
  between macOS and Linux that would otherwise make a document saved on one
  report false staleness on the other. A projected `Ellipse`'s `rotation` is
  additionally FOLDED onto `(−π/2, π/2]` before it is emitted or hashed, because a
  major axis is a line and `n_c`/`−n_c` are the same circle: without the fold the
  sign of the source's axis would reach the hash and two identical projected
  pictures could report different staleness.
  `protocolVersion` stays 1; no handshake axis and no worker fingerprint moves.
  New fixture `project_to_sketch_plane.ndjson`; no existing fixture shape moves,
  **no fixture bump**.
- **2026-09-01 — §7.3 `Hole.thread`, an OPTIONAL cosmetic-thread block** (WP-T1;
  cross-track sign-off recorded 2026-09-01). Presence-discriminated and
  ORTHOGONAL to `holeType`: absent is an unthreaded hole and is BYTE-IDENTICAL
  to every record written before this field existed — `skip_serializing_if`,
  matching the `distance2`/`angleDeg` Chamfer precedent rather than the bare
  `cb*`/`cs*` shape — so no hash and no fixture shape moves for an absent
  thread. `thread: { standard, designation, majorDiameterMm, pitchMm, depthMm,
  detail }`; only `standard: "ISO261"` is defined.
  **Option B is the geometry rule: `params.diameter` IS the drilled hole,
  threaded or not.** The frontend fills it with the ISO 261 TAP-DRILL diameter
  (major − pitch) when a thread is chosen, exactly as it already fills a
  clearance diameter from ISO 273 — the SAME pattern standard-size tables
  already use, just a different published table. The worker's geometry reads
  NOTHING from `thread`: the drill, the `cb*`/`cs*` seats, the tool solid and
  the cut are bit-for-bit what an unthreaded hole of the same `diameter`
  produces. This was chosen over a worker-side thread-cutting geometry (which
  would have required new OCCT machinery and diverged Rust's planner hash from
  the worker's actual build) and over a `tapDrillMm` companion field (two
  copies of the drilled diameter would only ever be one edit away from
  disagreeing — `diameter` stays the single source of truth).
  `standard`/`detail` are closed enums, `designation` is a ≤32-byte display/BOM
  label (never a lookup key), `majorDiameterMm` is a plain number (a resolved
  table fact, NOT expression-drivable — a later table revision must not
  silently re-cut the document), `pitchMm`/`depthMm` are scalars (§4) and ARE
  expression-drivable, `depthMm: null` means the thread runs the full hole
  depth. Rust refuses at authoring: non-`"ISO261"` `standard`, an empty or
  oversized `designation`, a non-finite/non-positive `majorDiameterMm` (also
  capped at 1000 mm) / `pitchMm` / `depthMm`, and `pitchMm >= majorDiameterMm`.
  The worker does NOT re-check any of those — provenance it never consumes,
  the same trust boundary `PlaceComponent`'s `source.params` draws for a
  `document` source.
  **`detail` is the one field the worker DOES check**, reusing the SAME
  vocabulary `PlaceComponent.source.params.thread_detail` already shipped
  (`"cosmetic" | "simplified" | "modeled"` — one word, one meaning, on this
  wire), so a `detail` this worker cannot honour is never silently answered
  with a plain hole: only `"cosmetic"` is implemented in this wave;
  `"simplified"`/`"modeled"` refuse with a recoverable `OP_FAILED` carrying
  `detail.diagnostics[].reasonCode` `HOLE_THREAD_DETAIL_UNSUPPORTED`, and an
  unknown or absent `detail` beside a present `thread` refuses with
  `HOLE_THREAD_DETAIL_UNKNOWN`. Documented here in §7.3 prose, not the §7.2
  publication-`reasonCode` table — both new codes are `OP_FAILED` preflight
  refusals, the same non-publication-table precedent `HOLE_DISJOINT_RESULT`
  and `UNSUPPORTED_HOLE_RESULT_POLICY_VERSION` already set. The §8 top-level
  `error.code` taxonomy is closed and does not grow.
  Export is unchanged (a cosmetic thread is annotation — STEP/STL/3MF carry the
  drilled geometry and nothing else); `resultPolicyVersion` is untouched (it
  governs solid-count publication only). New fixture `hole_threaded.ndjson`; no
  existing fixture shape moves, **no fixture bump**. `protocolVersion` stays 1;
  no handshake axis or worker fingerprint moves.

- **2026-09-06 — Fillet acceptance envelope: approximated blends accepted
  under a fit bound plus a radius-relative section budget, with a warning;
  range-analyzer remnant floor; chamfer parity (kernel-hardening WP-G).**
  [§7.3](#73-op-payload-schemas-vertical-slice) Fillet: blend faces are
  classified analytic / approximated by surface type; analytic contours keep
  the exact 1e-9 budgets; approximated contours publish when the fit is within
  the authoring resolution, the section residual within `min(r · 1 %, 0.05 mm)`
  and the G1 error within `4 · tol / r` (capped 1e-2 rad), and carry the new
  [§7.2](#72-regen--executeplan) `warning` `FILLET_BLEND_APPROXIMATED`; a fit
  coarser than the authoring resolution or a section residual above
  `min(r · 1 %, 0.05 mm)` is the new refusal `FILLET_BLEND_TOO_COARSE`; evidence gains `blendSurfaceClass`,
  `approximationTolerance`, `maxContourVertexValence`; `AnalyzeEdgeOpRange`
  reports `remnantFloorHit` and never advances `bestKnownMax` onto a
  sub-resolution remnant; Chamfer gains the Fillet tolerance ceiling and
  `CHAMFER_INVALID_RESULT`; the §7.6 `AnalyzeEdgeOpRange` result gains optional
  `remnantFloorHit` / `remnantFloorMeasure` and a remnant probe is a
  non-success. Constants `kRelSection = 0.01`, `kSectionCeiling = 0.05 mm`,
  `kTangencyFactor = 4` (measured 2026-09-06 on OCCT 8.0.1: the approximated
  blend faces of the two probe cases carry `BRep_Tool` tolerances 5.06e-5 /
  1.16e-5 mm (1.0e-4 / 6.3e-5 with their sub-shapes) against section residuals
  1.97e-3 / 2.87e-3 mm — 39× and 247× the tolerance, because the residual is
  curvature-derived — and G1 errors 1.24e-5 / 4.94e-6 rad = 0.49 / 0.42 of
  `tol/r`; the draft's positional multiplier `max(k·tol, res)` with `k ≤ 8` was
  therefore unsatisfiable and replaced by a fit bound + a radius-relative
  section bound). The adaptive budget is a new call
  site in fillet publication only; the shared limit functions used by
  OffsetFace, blend recognition and reconstruction are untouched. *Fixture:*
  `fillet_approximated_blend.ndjson` (a Ø20 boss on a Ø40 shaft filleted r = 2
  publishes with the warning and `$present` evidence; the same radius on a box
  edge publishes with none; the two tolerance-derived numbers
  `approximationTolerance` and `allowedTangencyRadians` are `$any`, the
  tolerance-independent `allowedProfileError` 0.02 is literal). Kernelbench,
  MEASURED 2026-09-06 (first pass, before the exact-first rule): `fillet/
  foundation:t0` 136 rows unchanged; `fillet/matrix:m1` 336 records, 0 gating
  failures, 330 pass / 6 characterization (unchanged verdicts — the six fail in
  raw OCCT too); 92 `matrix.cylinder-cylinder.*` rows moved by `normalizedDigest`
  only because the class alone widened their budgets and emitted the warning —
  which the adversarial review showed to be WRONG for that family (its B-spline
  blends measure 6e-16, machine-exact). The exact-first rule above closes it:
  an exact blend keeps its exact budget and no warning, so the final m1 count
  of moved rows is recorded in TODO.md § WP-G from the gate run (expected: the
  analytic 242 and the exact B-spline family byte-identical). The
  digests are re-recorded with that reason in TODO.md § WP-G (the manifest
  carries no reason field). The kernelbench semantic validator
  (`worker/src/benchmark/SemanticValidation.cpp`) had hard-coded exact gates
  independent of the fillet limits; four are now class-aware as
  `max(exact, adaptive)` with the same constants (`constantRadius` stays exact —
  a law comparison). The §7.6 `remnantFloorHit` / `remnantFloorMeasure` fields
  stop at the wire (no Rust DTO, no consumer yet). All new fields are additive; no existing
  fixture shape moves, **no fixture bump**; `protocolVersion` stays 1; no
  handshake axis and no worker fingerprint moves. Cross-track sign-off:
  protocol-auditor BEFORE-code review recorded below once complete.

- **2026-09-05 — Worker liveness, restore fencing, executor hazards
  (kernel-hardening WP-H).** [§7.1](#getworkerhead) `GetWorkerHead` is answered
  from a dedicated status thread (internal, no lane) within 100 ms while a
  kernel-lane job runs, and gains additive `inflight { verb, id, jobId, ageMs,
  sinceProgressMs } | null` and `hasRestoredBase`. [§8](#8-error-taxonomy)
  wedged-op rule: Rust `SIGKILL`s when `sinceProgressMs` exceeds 180 s
  (`ExecutePlan`) / 60 s (`Tessellate`, `Export*`) / 30 s (other), measured since
  the last progress/event/chunk frame; the 5 s × 2 ping rule stays for a process
  that answers nothing. [§7.7](#restorecheckpoint) `RestoreCheckpoint` installs
  into a restored-base slot and leaves the head untouched (its result
  `snapshotId` now echoes the unchanged head — the one result-semantics change);
  [§7.2](#72-regen--executeplan) `ExecutePlan` CONSUMES `baseCheckpoint` (the
  fourth fence case: `expectedBaseHash` against the base's hash; a plan without
  it drops the base; an unknown base is `PROTOCOL_ERROR` and Rust re-plans from
  0). [§7.6](#tessellate) `Tessellate` and [§7.8](#78-io) `ExportGeometry` /
  `ExportStep` / `ExportStl` / `ExportObj` accept an OPTIONAL `snapshotId`
  (absent = live head, byte-identical) and refuse `STALE_PREVIEW` on mismatch
  with nothing written; Rust's mesh cache re-reads the head once and re-issues.
  [§3.4](#34-event-worker--rust-non-terminal) serialization fallback keeps the
  frame kind (an unserialisable event becomes a same-kind event carrying one
  `EVENT_SERIALIZATION_FAILED` diagnostic, never a terminal) and DROPS the binary
  tail (`binLen` 0 — the old fallback shipped the tail behind an envelope with no
  `bin` table). [§7.2](#72-regen--executeplan) `ARTIFACT_TESSELLATE_FAILED`
  warning (an artifact failure no longer fails a prepared plan); late-cancel
  rule (nothing stored); Rust `Drop` guard issues `DiscardPrepared` for a dropped
  prepared regen. *Reasons (measured red-first 2026-09-05, `worker_chaos.rs`, `restore_fencing.rs`,
  `test_dispatcher_fallback.cpp`, `test_executor_hazards.cpp`):* a 4 s op
  streaming `progress` under the 10×-scaled ping rule was `SIGKILL`ed at 1.2 s
  (session-executor-1); a restore bumped `snapshotId` 2 → 3 and an unfenced
  `Tessellate` answered the rolled-back 25 mm box instead of the 60 mm head
  (session-executor-2); a prepared future dropped 300 ms into a plan left
  `hasScratch: true` (session-executor-4); the fallback error frame carried an
  8-byte tail with no `bin` table, turned an unserialisable event into a
  terminal and left the request with TWO terminals (session-executor-3); a
  cancel raised on the last `planStep` still stored the scratch behind
  `ok:true` (session-executor-4). The `attach_tessellate` try/catch could not be
  shown red — `tessellate_body` returns `ok:false` rather than throwing on every
  pathological body tried — and lands as a guard with a test injection point. *Fixtures:*
  `restore_checkpoint_base.ndjson` (head unchanged after a restore; a plan
  without `baseCheckpoint` drops the base; an incremental plan against the base
  fences on the base hash and publishes) and `reader_snapshot_fence.ndjson`
  (`Tessellate` with a stale `snapshotId` refuses `STALE_PREVIEW` and with none
  serves the head; `ExportStl` stale leaves no file); the status-thread latency,
  the late-cancel rule and the fallback are worker ctests (the NDJSON harness is
  sequential). Rust-side: `TessellateRequest` and the export request structs
  gain an optional `snapshotId`; `WorkerHeadResult` in `onecad-worker-stub`
  mirrors `inflight` and `hasRestoredBase` (the stub is a wire producer both
  the chaos lane and CTest depend on — it now runs reader / kernel / status
  threads, `HANG_ON` blocks its kernel lane only, and `DEAF_ON`, `SLOW_ON` /
  `SLOW_MS` / `PROGRESS_EVERY_MS`, `STALE_ON` / `STALE_TIMES`, `IGNORE_DISCARD`
  are new hooks); `Death::Wedged` is a new supervisor death reason. The worker
  also sanitises non-finite numbers at the `planStep` producer
  (`sanitize_non_finite`, a `null` in place of the value). One observable
  ordering effect: a PIPELINED client that interleaves `GetWorkerHead` with
  kernel-lane requests now receives the head response ahead of the kernel
  lane's — legal under §5.1 (no cross-verb FIFO is promised), and the
  projection-determinism transcript (`check_project_to_sketch_plane_frames.sh`)
  therefore excludes `GetWorkerHead` from its byte-compared stream and drains
  through `Debug.Busy {durationMs: 0}` instead. All new fields are additive and optional; no existing fixture
  shape moves, **no fixture bump**; `protocolVersion` stays 1; no handshake axis
  and no worker fingerprint moves. Cross-track sign-off: protocol-auditor
  BEFORE-code review 2026-09-05, `approve_with_changes` (five blocking edits —
  the substitute event payload must carry `stepIndex`, `EVENT_SERIALIZATION_FAILED`
  is a diagnostic `code` not a `reasonCode`, the 100 ms promise is qualified to a
  drained stdout, credit-blocked time counts as progress, a wedge kill is an
  abnormal exit feeding the crash breaker with a distinct `Wedged` death — plus
  the restored-base lifetime in one place, the existing `CANCELLED` terminal for
  a late cancel and the 10 s `AnalyzeEdgeOpRange` row; all applied); AFTER-landing
  schema-vs-code review 2026-09-05, `approve_with_changes` (the "failed step"
  over-claim corrected, a Rust `parse_plan_step` test for the substitute, the
  `worker_lifetime` hang test moved to `DEAF_ON`, `ExportStep` excluded from the
  writer retry; both fixtures replayed green in both lanes, ctest 186/186, the
  three Rust targets 19/19 · 7/7 · 1/1, fingerprint unchanged; the landed
  counts are in TODO.md § KERNEL HARDENING § WP-H).

- **2026-09-04 — Component mates re-seat on the resolved geometry; gear
  referenceability enforced; generator bounds (kernel-hardening WP-I).**
  [§7.3](#73-op-payload-schemas-vertical-slice) `PlaceComponent.mate`: a
  coincident seat is PROJECTED onto the resolved plane along its normal
  (`frame.origin` becomes REQUIRED on a coincident frame); a solved seat outside
  the resolved face halts the new op-built §9 item `mateSeatOffFace`; additive
  optional `targetAxis` / `targetSidedness` (frozen by the §7.2 adoption on the
  mate's first regen — the client sends neither — hash-neutral when absent) and the re-seat rule `resolvedAxis · targetAxis < −0.5` ⇒ frozen
  placement + the op-built §9 item `mateAxisReversed` (two same-face candidates at
  a tie, `label`ed; repair `RepairMateAxis { keepWorldDirection }` rewrites
  `flipped` and re-freezes the axis — `flipped` stays the only orientation bit; a
  second persisted sign was proposed and rejected because one orientation would
  then have two encodings). [§7.2](#72-regen--executeplan) additive
  `planStep.mateResolved { axis, sidedness }` on every resolved cylindrical mate,
  adopted ONCE by Rust into records that carry no `targetAxis`
  (`MATE_AXIS_ADOPTED` info) — the migration path for documents authored before
  this build. [§7.5](#classifyelement) `ClassifyElement` cylinder frames gain
  optional `sidedness` (`pin` | `hole`, the §10 v4 `outward` evaluation).
  [§7.3](#73-op-payload-schemas-vertical-slice) `Gear`: the referenceability
  promise is now ENFORCED — a plan-derived geometric classifier (caps: planar ∥
  axis; bores: cylinders PARALLEL to the axis below the ROOT radius; edges and
  vertices iff every adjacent face is referenceable) applied at `BindElementIds`
  (the mint) and in the plan-step candidate pool (`AcquireElementIds` mints
  nothing and is unchanged), refusing `REF_UNRESOLVED` / `reasonCode`
  `GEAR_FACE_NOT_REFERENCEABLE`; the two planar CAPS join the allow-list
  (amendment, reasons in §7.3); a stored ref on a refused element halts
  `needsRepair` — a tracked id that names one is a record defect and halts
  WITHOUT re-running the ladder (it must never be repointed at a cap or bore) —
  the one deliberate behaviour change of this entry, since nothing refused such
  a promotion before (measured 2026-09-04:
  `worker/tests/test_gear_referenceability.cpp`, a flank bound through
  `BindElementIds` and reported present; the `gear_body_op_ids` helper existed
  and was called from nowhere). Bounds `teeth ∈ [3, 400]`, `sampleCount ∈ [2, 256]`,
  gear `height ≤ 1000` (`GEAR_PARAM_OUT_OF_RANGE`) and, for `generator`
  components, `length ∈ (0, 1000]` mm with `length / pitch ≤ 500` turns
  (`GENERATOR_PARAM_OUT_OF_RANGE`), both `OP_FAILED` preflight refusals with the
  offending value in `evidence` (the generator bounds are a new §7.3
  `PlaceComponent` bullet: `iso4762` is the only family that reads `length`, the
  turns bound applies to `simplified`/`modeled` detail only, `pitch` is
  table-derived); the gear build polls the cancel token per tooth and the thread
  ring construction per ring — two NEW cancellation points, so a `PlaceComponent`
  or `Gear` step can now end `CANCELLED` mid-construction (the bore and thread
  booleans themselves stay uninterruptible — WP-K). Gear referenceability fires at
  `BindElementIds` and in the plan-step candidate pool; `AcquireElementIds`
  mints nothing and is unchanged. A document carrying a resolved cylindrical
  mate sees one added optional key on that step's `planStep` under this build. *Reasons (measured
  red-first 2026-09-04, `test_component_mate_reseat.cpp`, `component_ops.rs`,
  `test_component_generators.cpp`, `record.rs`):* a coincident-mated screw stayed 3
  mm in the air after a 5 → 8 mm plate edit (component-gear-0); the same hole
  rebuilt with a reversed parametric axis spun the component 180° with no item
  (component-gear-5); a seat 20 mm past the face's edge published silently; a
  1 000 000 mm M6 screw built in 1.3 ms; `teeth = 100000` validated. *Fixtures:*
  `place_component_mate_reseat.ndjson` (plane move follows by an exact +3; reversal
  halts with the two labeled candidates, `resolvedSidedness`, and the body still
  `created` on the halted step; off-face halts with its single candidate) and
  `gear_face_refusal.ndjson` (tooth FACE and tooth EDGE Bind refused by name with
  `GetWorkerHead` identical either side; bore, cap and bore-rim edge bound; a
  plan-step ref on tooth geometry halting without a bind). All new fields are additive and optional; no
  existing fixture shape moves, **no fixture bump**; `protocolVersion` stays 1;
  no handshake axis and no worker fingerprint moves. Cross-track sign-off:
  protocol-auditor BEFORE-code review 2026-09-04, `approve_with_changes` — six
  edits applied (the item `refId` is `<opId>.input0`, the bore threshold is the
  root radius with a parallel-axis rule that keeps `offsetHole`, Acquire is
  unchanged and Bind carries `bindingIndex`, the generator bounds bullet was
  missing from §7.3, `MATE_AXIS_ADOPTED` is Rust-side and the adoption moves the
  planner hash inside `finish_regen`, refused gear faces leave the ladder's
  candidate pool so `no-candidates` stays a ladder outcome); the after-landing
  schema-vs-code pass is recorded in TODO.md § KERNEL HARDENING § WP-I.

- **2026-09-03 — Chamfer reference face as a persisted typed ref (kernel-hardening
  WP-F).** [§7.3](#73-op-payload-schemas-vertical-slice) Chamfer: additive
  `referenceFaces[]` — `{edgeId, faceId}` pairs, ONE per tangent contour, keyed by
  an edge of the contour; the face refs ride `inputs[]` AFTER the edge refs in the
  positional `<opId>.input<N+i>` slots and resolve through the §10 ladder; the
  paired edge becomes the contour's seed; adjacency, coverage and agreement are
  enforced by name (`CHAMFER_REFERENCE_FACE_NOT_ADJACENT` / `_CONFLICT`, top-level
  `OP_FAILED`, `stage:"resolve"`, `evidence.chamfer`; an UNCOVERED contour is never
  a refusal — it halts `needsRepair` so a per-pick repair converges);
  REQUIRED on new asymmetric records; the legacy smaller-ordinal rule is REMOVED —
  an asymmetric record halts `needsRepair` for every contour without a pair, in
  every lane, with the new [§9](#9-needsrepair-payload) op-built reason
  `legacyReferenceFace` (+ optional `seedEdgeId`; repair is a CREATE on the empty
  slot; one repair item per legacy chamfer contour on the first open under this
  build is the recorded migration path — a per-plan `editedFrom` gate was tried and
  rejected because REDO and timeline previews omit the claim). [§7.6](#prepareedgeop)
  `PrepareEdgeOp`: every accepted `edges[]` entry gains `contour` and
  `adjacentFaces` (TopoKeys, face-ordinal ascending, `IsSame`-deduplicated). The
  ownership gate accepts a face primary in a Chamfer's trailing slots `≥ N`.
  Non-v1 records (no `tangentClosureVersion`) key the pairs per EDGE.
  *Reason (measured red-first 2026-09-03, `worker/tests/test_chamfer_reference_face.cpp`
  on `e781272`):* the reference face was the adjacent face with the smaller
  SNAPSHOT-SCOPED ordinal, so an upstream feature that reordered the face map
  mirrored the chamfer's legs — a 40×20×10 box, `radius` 4 / `distance2` 1 on a
  top edge, plus a Ø6 hole in a wall the chamfer never touches: the 4 mm leg moved
  from the wall (y∈[0,1], z∈[6,10]) to the top (y∈[0,4], z∈[9,10]) with the removed
  volume (80 mm³), the face count and every existing check identical (finding
  fillet-chamfer-0); `AddDA` shares the defect. The contour seed itself
  (`contour.front()`, the smallest edge ordinal) was ordinal-derived, which is why
  the pair is keyed by an edge and not by position. *Fixtures:*
  `chamfer_reference_face.ndjson` (`PrepareEdgeOp` adjacency sorted; a typed pair
  accepted in its slot; the pair still resolving after an ordinal-permuting upstream
  hole; the `NOT_ADJACENT` refusal with the head untouched; an uncovered second
  contour halting `needsRepair` on slot `input3`) and
  `chamfer_reference_face_legacy_needsrepair.ndjson` (legacy record: halts with
  `legacyReferenceFace` + `seedEdgeId` + the two adjacent-face candidates with no
  edit context, with `editedFrom` 1 and with `editedFrom` 2 alike, for `distance2`
  and for `angleDeg`; an equal-leg record is untouched). The pre-existing
  `chamfer_angle_distance.ndjson` (2026-08-24) authored its asymmetric rounds
  without a pair and was UPDATED to carry one (`f:1`, the face the removed chooser
  picked, so its geometry numbers in `test_wp6_ops.cpp` are unchanged) — the FIRST of
  the two deliberate behaviour changes of this entry: a pair-less asymmetric Chamfer
  used to succeed and now halts. The SECOND applies to Fillet as well: an edge or face
  ref whose `elementId` the partition tracks on a DIFFERENT body or as a DIFFERENT kind
  is now §9 state (`no-candidates`, `ladderFailed:"descriptor"`) instead of falling
  through to the descriptor rung, where it could re-bind an element the record never
  named (a face slot carrying an edge id; a ref resolving against a body it never
  named). A tracked-but-mismatched id is a record defect, and the identity spine's rule
  applies: deterministic `NeedsRepair` beats a silent wrong bind; the geometry (which physical face carries the 4 mm leg) is pinned in
  ctest, the `IsSame` de-duplication on a cylinder seam in ctest too. All §7.3 params
  fields and the §9 fields are additive and optional; the two §7.6 response fields
  are REQUIRED on every accepted entry of a worker at this build id (app and worker
  deploy lockstep, §13). No existing fixture shape moves, no fixture bump;
  `protocolVersion` stays 1; no handshake axis and no worker fingerprint moves.
  Cross-track sign-off recorded 2026-09-04 — protocol-auditor: schema-vs-code review
  (read-only), `approve` after every filed change was applied (three passes: the first
  rejected the per-`edgeIds` form, the `<opId>.referenceFaces[i]` refId grammar, the
  `editedFrom ≤ step` predicate and the `QueryElement` placement of the adjacency
  list; the second, after the worker's adversarial review, removed the per-plan
  `editedFrom` gate in every lane; the third re-verified schema-vs-code on the landed
  diff and pinned the second behaviour change above). Fixtures replay green in BOTH
  lanes: `canonical_chamfer_reference_face` (26 expectations),
  `canonical_chamfer_reference_face_legacy_needsrepair` (25) and the updated
  `canonical_chamfer_angle_distance` (30) under `worker_harness`, plus the Rust
  real-worker lane (`crates/onecad-app/tests/chamfer_reference.rs`, `chamfer_angle.rs`,
  `topology_rebind.rs`) and the worker probe `chamfer_reference_face`.
  `scripts/check-worker-stdout-hygiene.sh` clean; `onecad-protocol` and the Dispatcher
  untouched, so no frame, handshake, `protocolVersion` or worker-fingerprint axis
  moves. Worker + Rust gates re-verified by the orchestrator (ctest and `cargo test
  --workspace` counts in the TODO.md § KERNEL HARDENING gate row).

- **2026-09-03 — Region identity by anchor + robust detection + solve residual
  (kernel-hardening WP-B).** [§7.3](#73-op-payload-schemas-vertical-slice) Extrude /
  Revolve: additive `regionAnchor` with the exact-id → anchor-cell → refuse order
  and the [§7.2](#72-regen--executeplan) `warning` `REGION_REBOUND_BY_ANCHOR`
  (§7.4's V3 fails-closed rule re-stated to cover the announced anchor bind);
  [§7.4](#74-sketch-solver-lane) additive `maxResidual` on `SketchUpsert` /
  `EndGesture`, REPORTING ONLY (per-constraint, own dimension; no decision changes).
  Detector: split-curve fragments sampled by chord tolerance (0.01 mm) instead of a
  fixed 16 segments; curve pairs bbox-culled before the 4096 cap; a degenerate entity
  is skipped and reported with the new §7.2 warning `SKETCH_ENTITY_DEGENERATE` instead
  of refusing the whole graph. *Reason (measured red-first 2026-09-03):* a V3 region id
  embeds intersection parameters, so editing the radius of a circle crossing a
  rectangle orphaned the extrude bound to the rectangle cell (`regionId … matched no
  selectable region`); the 16-segment polygon of a 240° R=100 arc has a 0.86 mm
  sagitta and drops a 1 mm hole 0.8 mm inside the rim; a closed 100-line profile
  refused `profile refinement exceeds curve-pair limit` (C(100,2) = 4950 > 4096); the
  contradictory-constraint probe came back `Diverged`, so no solver decision changes —
  the residual is reported for the UI and a future gate. *Fixtures:*
  `region_anchor_rebind.ndjson`, `sketch_solve_residual.ndjson`. `regionAnchor` and
  `maxResidual` are additive optional fields, so no existing fixture shape moves, no
  fixture bump; `protocolVersion` stays 1; no handshake axis and no worker fingerprint
  moves. One persisted-binding consequence is deliberate: hole parenting is decided
  against the sampled polygon and holes are hashed into the `cell-v3` id, so a document
  whose cell USED to lose a hole to the 16-segment sagitta now gains it, its id changes
  and a persisted Extrude/Revolve bound to that cell goes stale — rescued by the anchor
  when one is present, refused by name (and re-picked) when not; that is the geometry
  the model actually contains, not a regression. Also in this change, outside the wire:
  `finish_sketch` commits the timeline record BEFORE computing regions (finding
  sketch-regions-3). Cross-track sign-off recorded 2026-09-03 — protocol-auditor:
  schema-vs-code review (read-only), `approve` after every filed change was applied
  (two passes: B1–B9/M1–M9, then C1–C3); worker + Rust gates re-verified by the
  orchestrator (ctest and `cargo test --workspace` counts in the TODO.md § KERNEL
  HARDENING gate row).

- **2026-09-01 — §7.3 scalar `expr` is an opaque core-owned expression; the core
  no longer emits it on the wire** (DAILY DRIVER v2 WP-E; cross-track sign-off
  recorded 2026-09-01). Prose-only NARROWING, no shape change, no fixture bump:
  `expr` was documented as "a bare V1 variable name"; it is now an arithmetic
  expression with variable references and unit suffixes, evaluated by the Rust
  core (`onecad-core::expr`), and the core strips it before lowering so the
  worker sees `{ "value": … }` only. The worker never read `expr` (verified —
  zero references in `worker/src`), so every existing reader stays legal; the
  string is also excluded from the planner hash on the typed path (`Operation::
  Opaque` params are untouched), so `=w*2` and `=2*w` plan identically.
  `protocolVersion` stays 1; no handshake axis or worker fingerprint moves.

- **2026-09-01 — §7.3 `PlaceComponent` `source.kind = "profile"`** (Component
  Library WP-C; cross-track sign-off recorded 2026-09-01). Vendor extrusion stock
  arrives as one fixed length — a 500 mm aluminium stick — while the component has
  to be placeable at any length, and none of the three existing kinds could express
  it: `embedded`/`document` are BAKED solids by definition, and `generator`
  has no blob copy-in path at all (`ComponentSourceRef::blob_ref` returns `None`
  for it, and four separate mechanisms key off that walk). So `profile` is the
  fourth `source.kind` and the third blob-backed one: one canonical planar FACE
  plus a `params.length`, and the worker builds the solid by prism.
  **Additive, and byte-identical when absent.** Serde is internally tagged on
  `kind`, so no existing record's bytes or planner hash move; `blob_ref()` gains
  one arm and the blob copy-in, refcount, `source.path` injection and sha256/
  format validation all follow from it unchanged. `codec` is pinned to `"brep"`
  by name — the `step` and `xbf` readers on this lane return solids, and
  accepting them would answer a face question with a solid reader.
  **`params.length` is a REGEN INPUT, not provenance** — the one place this kind
  diverges from `document`, whose `params` the worker still ignores. It is
  covered by the planner hash, so an edit moves geometry, and
  `setComponentParams` handles it with an in-place param merge and NO re-bake
  (there is no authoring document to replay). The worker re-checks THREE
  canonicality properties — plane `z = 0`, normal `+Z`, and the AREA centroid on
  the origin — each one cheap measurement. Only the principal-axis half of the
  canonical frame stays an authoring rule in the library spec, because that one
  needs a per-regen eigen-solve with a platform-sensitive degenerate branch and a
  component must not start refusing over a last bit. The centroid is NOT in that
  category and is checked: without it an off-centre face places the instance away
  from its `placement.translate` with nothing refusing, which is the
  silent-wrong-position failure, not a cosmetic one.
  Refusals are recoverable `OP_FAILED` with `detail.diagnostics[].reasonCode` in
  six values: `PROFILE_BLOB_NOT_ONE_FACE` | `PROFILE_FACE_NOT_PLANAR` |
  `PROFILE_FACE_NOT_CANONICAL` | `PROFILE_LENGTH_INVALID` |
  `PROFILE_CODEC_UNSUPPORTED` | `PROFILE_FORMAT_UNSUPPORTED`. The two
  blob-plumbing legs (unmaterialized blob, unreadable path) keep the generic
  `OP_FAILED` every blob kind shares — they diagnose the file system, not the
  face. The §8 top-level code taxonomy does not grow.
  `DetachComponent` inherits the kind unchanged. `protocolVersion` stays 1; no
  handshake axis and no worker fingerprint moves. New fixture
  `place_component_profile.ndjson`, no existing fixture shape moves, **no fixture
  bump**.

- **2026-09-01 — §7.8 `ExtractPrismProfile`** (Component Library WP-C ingest;
  cross-track sign-off recorded 2026-09-01). New read-only, snapshot-fenced verb:
  is this body a prism, and if so write its canonical end-cap face. It exists
  because nothing else could do it — `ExportGeometry` flattens to SOLIDS and
  refuses a body with none, `QueryBodyTopology` returns counts with no face
  addressing, and `ProjectFaceBoundary` needs the face already found and is
  permanently lossy outside Line/Circle/Arc.
  **It writes a FILE, not a bin tail** — the `ExportGeometry` shape rather than
  the `InspectStep` one. Deliberate: the digest then rides the JSON envelope,
  where the golden-fixture lanes can actually assert it. Neither harness
  implements `@file` or `binSha256`, so bytes in a tail can never be pinned by a
  fixture, and a determinism claim nothing can falsify is not a claim.
  Fenced like `PrepareOffsetFace` and for the same reason — the answer is frozen
  into a package — so a stale `snapshotId` is `STALE_PREVIEW` (§8's row gains
  this verb). Unknown body is `REF_UNRESOLVED`, matching `QueryBodyTopology`;
  there is no `present` field because no miss branch is left. Prism-ness is
  PROVED by THREE tests — one structural, two measured — and failing any is a
  refusal ANSWER (`ok:true`, `refusal.code:"notAPrism"`) carrying both
  `volumeRatio` and `areaDelta`, so a cross-drilled stick refuses with a number
  rather than a shrug. The structural test (no axis-perpendicular planar face
  strictly between the caps) is load-bearing, not belt-and-braces: a 20×20 stick
  fused end to end onto a 40×10 one has equal cap areas AND a volume that is
  exactly area×length, so both measurements accept it and only the step face at
  the junction refuses. The two measured gates carry the same 1e-6 margin,
  because independently rounded vendor caps have no 1e-9 in them.
  The in-plane canonical frame is tie-broken by a rule that reads only the SHAPE
  (quantised, sorted vertex lists over the candidate frames), never a raw
  eigenvector sign or the source's world pose — either of those would make the
  blob a function of the input file's orientation and silently break dedup for
  two ingests of the same physical profile. The isotropic branch — a SQUARE
  section, the commonest one there is — additionally needs a shape-derived seed
  for the intermediate frame, because there the eigenvectors carry no information
  at all; the §7.8 text states that as part of the rule. It mints nothing,
  publishes nothing, and leaves `GetWorkerHead` byte-identical.
  `protocolVersion` stays 1. New fixtures `place_component_profile.ndjson` and
  `extract_prism_profile_refusal.ndjson`; no existing fixture shape moves, **no
  fixture bump**. The cross-PROCESS half of the determinism claim is gated by
  `canonical_extract_prism_profile_bytes`, which replays the fixture in two fresh
  workers and `cmp`s what each wrote — no digest literal is pinned anywhere,
  because libm differs across macOS and Linux and a frozen SHA-256 would gate the
  platform instead of the determinism.

- **2026-08-24 — §7.4 `entityStates` (per-entity constrained state)** (Sketch UX
  Phase 3; cross-track sign-off recorded 2026-08-24). The solver lane could report
  only a WHOLE-SKETCH verdict, so a sketch with one pinned-down line and one free
  circle was a single `UnderConstrained` and the frontend had nothing to colour with.
  New **optional additive** map on the `SketchUpsert`, `BeginGesture` and
  `EndGesture` results, keyed by **wire entity id** (the `curves` keyspace — an
  inline-minted point has no wire id and never appears), valued with exactly **three
  camelCase tokens**: `underConstrained` | `fullyConstrained` | `conflicting`. An
  absent map means the worker has nothing to say; an entity absent from a PRESENT map
  is unknown and MUST NOT default to `underConstrained`.
  **Derivation is PlaneGCS's dependent-parameter set**, unioned over the entity AND
  every point it owns. The union is normative, not an implementation detail: a `Line`
  owns no parameter at all — its freedom is its endpoints' — and an `Arc` is pinned
  down only by all NINE of its parameters (center x/y, radius, start/end angle, and
  the two endpoint points the internal arc rules couple to them), so a narrower read
  mis-reports both. Two entities sharing one free point are BOTH `underConstrained`.
  **No per-entity DOF count, deliberately**: PlaneGCS reports null-space MEMBERSHIP
  per parameter, not entity-local freedom, so a count would be fabricated — and there
  is no `partiallyConstrained` for the same reason. `conflicting` outranks both and is
  projected onto every entity a conflicting constraint names, directly or through a
  point it owns (a wire dimension on a line lowers to a constraint between its
  endpoint POINTS, so the line is reachable no other way); the projection
  over-attributes by construction and is a HINT, with `conflicting[]` still
  authoritative.
  **An `Ellipse` omits the WHOLE map** — an ellipse is not registered with PlaneGCS,
  so the sketch takes the naive-DOF fallback and no diagnosis exists; a partial map
  would read as an authoritative one.
  **`SolveDrag` does NOT carry it**, normatively: the drag's tag(−1) drives are
  excluded from the diagnosis Jacobian so re-deriving buys nothing, a degenerate
  mid-drag pose makes it strobe, and it would cost ~8 KB/frame at 320 entities on the
  one path that runs at pointer rate. Consumers hold the `BeginGesture` map;
  `EndGesture` echoes it. Same gesture-fixed rule `dof`/`redundant`/`conflicting`
  already follow.
  `solverPolicyVersion` stays **1** — reporting only, solve behaviour and solved
  positions bit-identical, and `entityStates` MUST NOT enter any hash or signature.
  Additive — new fixture `sketch_entity_states.ndjson` (the first canonical fixture on
  the solver lane), no existing fixture shape moves, **no fixture bump**. The same
  entry documents the pre-existing `upserted: true` field on the `SketchUpsert`
  result, which the worker has always emitted and this file never showed.

- **2026-08-24 — §7.3 Chamfer `angleDeg` (distance-angle chamfer)** (WP6 item 1;
  cross-track sign-off recorded 2026-08-24). Optional skip-none Chamfer-only field
  in DEGREES (§7.3 op-param convention; the worker converts to the radians
  `BRepFilletAPI_MakeChamfer::AddDA` takes, the `Revolve.angleDeg` precedent).
  `radius` is measured on the SAME deterministic reference face `distance2` uses —
  the adjacent face with the smaller resolved face ordinal — and `angleDeg` is the
  angle between the chamfer face and that face, in the material, so `angleDeg: 45`
  on a 90° dihedral is exactly equal-leg and the far leg is `radius · tan(angleDeg)`.
  Pinning the reference face is the whole point: distance-angle is ambiguous without
  it, and a second rule on the same op would make a replayed document depend on which
  mode authored it. `angleDeg` and `distance2` are MUTUALLY EXCLUSIVE and a params
  object carrying both is refused BY NAME at all four trust boundaries (FSM → wire
  mapper → `edit/session.rs` → worker) rather than resolved by precedence — a silent
  precedence rule is how a user's second leg disappears. Absent ⇒ byte-identical to
  every existing document (equal-leg or two-distance, unchanged). Static validation is
  `0 < angleDeg < 180` exclusive, deliberately LOOSE: the true ceiling depends on the
  dihedral (an obtuse edge legitimately takes more than 90°), so geometric feasibility
  stays a recoverable `OP_FAILED` exactly as `radius` does. Fillet⇄Chamfer type-flip
  is rejected while set, the same field-identity precondition `distance2` carries.
  **§7.6 note:** `AnalyzeEdgeOpRange` remains an EQUAL-LEG oracle. Its bound MUST NOT
  be applied to a chamfer carrying `angleDeg` or `distance2` — it measured a different
  solid. Additive — new fixture `chamfer_angle_distance.ndjson`, no existing fixture
  shape moves, **no fixture bump**.

- **2026-08-20 — §7.6 new read-only verb `AnalyzeEdgeOpRange` (WP4).** Nothing in
  the stack could answer "what radius will this edge take?". The frontend clamped
  a fillet radius at a 0.1 mm floor with **no upper bound at all**, so the only
  way a user learned that 6 mm does not fit on a 10 mm box was to arm the op and
  watch it refuse. The textbook answer ("half the smallest adjacent face width")
  is not a bound this kernel is willing to publish — it is an estimate about an
  idealized corner, and it is measurably WRONG on the canonical case: one
  vertical edge of a 10 mm box blends until the radius consumes a whole adjacent
  face at 10 mm, not 5 mm. So the oracle is a REAL BUILD at the authoritative
  publication tier, and every reported number is backed by one that ran.
  **Purely additive**: a new verb, no change to any existing payload, and a
  caller that never sends it sees no difference. It mints nothing, creates no
  scratch and leaves `GetWorkerHead` byte-identical across dozens of OCCT builds
  (asserted in `protocol/fixtures/analyze_edge_op_range.ndjson`).
  Three things are worth reading twice. **`provenUpperBound` is the smallest
  infeasible probe ABOVE `bestKnownMax`, not the smallest refusal overall** —
  feasibility is not known to be monotonic (the kernelbench suite carries a
  `HiddenIsland` executor precisely because "everything below the max works" is
  an assumption), and with an island present the smaller refusal bounds nothing.
  **`confidence` is a total decision tree**, not advice: `nonMonotonic` obliges a
  consumer to honour the intervals, and `coarse` forbids clamping to
  `provenUpperBound` because a truncated search's frontier may sit far below it.
  **`limitingEntities` is EMPTY when OCCT did not attribute the failure** —
  inferring an attribution is forbidden, on the same principle that makes a
  deterministic `NeedsRepair` beat a silent wrong bind.
  Both cost stops (the `[8,128]`-clamped probe budget, default 96, derived from a
  measured 2.25 ms per probe and a 71-probe complete search; and the 1500 ms wall
  deadline checked between probes) end the search NORMALLY with `ok:true` — a
  truncated answer is still true, just looser. Only a §3.5 `cancel` errors, and
  it carries no partial result. Determinism is byte-identical for `converged` and
  `budgetExhausted` stops and **explicitly exempt for a `deadline` stop**, which
  depends on machine load by construction. `Chamfer` is supported through an
  equal-leg oracle with one stated caveat: `BRepFilletAPI_MakeChamfer` has no
  `UserBreak` hook, so a chamfer probe is only cancellable BETWEEN builds and the
  residual exposure is one uninterruptible build — identical to what the existing
  chamfer commit and preview paths already carry. The §8 `STALE_PREVIEW` row,
  which still said "(`PreviewOp` only)" after `PrepareEdgeOp` and
  `PrepareOffsetFace` had both adopted the code, now names all four fenced reads.
- **2026-08-20 — §7.3 `Extrude.ToFace` exact termination on a TILTED planar
  target (WP5).** A tilted target used to be refused by name, because the only
  thing the executor could build was a constant-distance flat cap — geometry the
  author did not ask for. It is now EXACT: the prism is built past the target
  plane's furthest reach and trimmed by that plane's half-space on the profile's
  side, so the terminating cap IS the target plane's surface and the height
  varies linearly across the profile. `BRepAlgoAPI_Common` with the KEPT side is
  the construction, not `Cut` with the discarded one: `Common` makes the result a
  subset of the prism, so no fragment of the ThroughAll far cap can survive an
  under-sized trim solid, and the only residual failure — losing material — is
  caught exactly by the cap-area identity `capArea · |d·n| == profileArea`.
  Measured on a 10×10 mm profile terminating on a plane through `(0,0,20)`: 45°
  gives 2500 mm³, 75° gives 3000 + 500·√3 = 3866.0254037844388 mm³, 5° gives
  2043.7443317629618 mm³, each `A · h(centroid)` to within 2.4e-16 relative, and
  the 0.01 mm and 10 m scalings of the 45° case hold to the same relative error.
  **This is a semantic change for a payload class**: a tilted `targetFace` has
  been refused since the 2026-08-15 bounded-face hardening (the entry below), and
  before THAT it fell through to the constant-distance division and committed a
  wrong flat cap — so the payload class has had two prior behaviours, and this is
  the third. What makes the change safe is not that it was always refused, but
  the §14 preamble: no worker has shipped against the prior text, and nothing in
  the tree carries a tilted-ToFace result to migrate. No fixture authored one
  (`protocol/fixtures/extrude_to_face_tilted.ndjson` is the first), the sole
  corpus expectation `toFace_sibling` is a perpendicular 5×5-to-top-face case at
  250 mm³, and no persisted document format records a computed cap. Payload
  shape, the `targetFace` semantic-ref contract and the NeedsRepair behaviour are
  all untouched. Curved, uncovered and degenerate targets STILL refuse, now with
  additive `diagnostics[].code` values (`EXTRUDE_TO_FACE_TARGET_NOT_PLANAR` /
  `EXTRUDE_TO_FACE_NOT_COVERED` / `EXTRUDE_TO_FACE_DEGENERATE`, TABLED in §7.3)
  where the refusals were previously message-only; the §8 top-level code stays
  `OP_FAILED` and every existing message is unchanged, so a caller matching on
  text sees no difference. The perpendicular lane is GEOMETRICALLY identical —
  same distance, same proof, same text — and its coverage refusal frame gains the
  `EXTRUDE_TO_FACE_NOT_COVERED` code, so one defect has one code in both lanes.
- **2026-08-20 — §7.3 OffsetFace `resultPolicyVersion: 3`, the blend-aware
  reading (WP3-C5).** V2's sweep offsets every face in the frozen G1 closure,
  and a fillet inside that closure is just another face to it: push a wall of a
  filleted box and the fillet INFLATES (R2 → R4) while the fillet's other support
  is dragged along. V2's semantic checker accepts that — the cylinder did reach
  `R + d` — so the operation succeeds and quietly destroys design intent. On the
  canonical 10³ box with one vertical edge filleted R2, pushing one support wall
  +2 gives 1405.6637061435916 mm³ at V2 and 1191.4159265358979 mm³ at V3, where
  only the picked wall moved. **`3` is a new READING of an unchanged payload, not
  a new payload**: `faceIds` is still the frozen closure and `primaryFaceIds`
  still the user's picks, and every byte a V2 record carries a V3 record carries
  identically. The worker now accepts `{2, 3}`; the blend-aware closure of
  `primaryFaceIds` must partition into moving ⊎ blends ⊎ fixed supports and equal
  `set(faceIds)` **in both directions** (V2 only checked one, so a stale stored
  set could silently select different faces — now `OFFSET_FACE_CLOSURE_MISMATCH`);
  each recognized cylindrical blend is suppressed, the offset runs on the reduced
  body, and the blend is rebuilt at its measured radius under a reproduction
  proof. With no recognized blend in the closure the V2 path runs
  byte-identically, and a blend the sampled recognizer reports AMBIGUOUS (>2 G1
  supports, or thin evidence) is TRAVERSED as a design face — a deliberate,
  recorded fallthrough to V2 behaviour, pinned by a fully-rounded-box test.
  Absolute distances are refused over a blend-bearing closure
  (`OFFSET_FACE_BLEND_WITH_ABSOLUTE_DISTANCE`, at `classify`, before distance
  planning) rather than reinterpreted. **Identity:** the three stages compose into
  one history; the suppressed-then-recreated blend face keeps its `ElementId` and
  arrives as `elementMapDelta.relabeled` (asserted only where the reproduction
  proof passed), and its two boundary edges are genuinely consumed and land in
  `.removed`, falling to the confidence-gated ladder rather than being
  synthesized onto a guessed successor. The `OFFSET_FACE_*` refusal family the
  V3 path emits is now TABLED in §7.3 — it was previously undocumented, including
  the pre-existing `UNSUPPORTED_OFFSET_FACE_RESULT_POLICY_VERSION` — with one
  stated exception: a publication-tier suppression refusal keeps the
  `GEOMETRY_INVALID` + `diagnostics[].reasonCode` form of §7.2 instead of being
  re-prefixed. **Migration: NONE, by design.** A stored `2` executes as `2`
  forever — the two versions build different geometry from identical bytes, so a
  load-time bump would change what an existing document rebuilds to. Fresh
  authoring emits `3`, and a deliberate user re-edit of an existing V2 feature
  re-authors it to `3` with a visible hint. **Fixture bump:** three new files,
  `protocol/fixtures/offset_face_v3_reblend.ndjson`,
  `offset_face_v2_unchanged.ndjson` and `offset_face_v3_refusal.ndjson`,
  registered as `canonical_offset_face_v3_reblend` /
  `_v2_unchanged` / `_v3_refusal`, all three verified non-vacuous. The V3/V2 pair
  is the same model and the same push under both readings and pins the IDENTITY
  difference only — no geometry number is asserted on the wire, because
  `json_subset` compares numbers exactly and NDJSON is the wrong instrument for a
  measured volume; those stay in `worker/tests/test_offsetface_reblend.cpp`. No
  existing fixture moves and no existing record's bytes change. Cross-track
  sign-off recorded as orchestrator-approved 2026-08-20 (single repo, both tracks
  land together). Worker and app deploy lockstep (§13), so "restage the sidecar
  before the frontend emits 3" is build discipline, not a compatibility concern —
  a stale dev worker refuses loudly with
  `UNSUPPORTED_OFFSET_FACE_RESULT_POLICY_VERSION`.
- **2026-08-20 — §7.2 the three RESERVED micro-topology `reasonCode` values are
  now implemented, behind bounds that default to DISABLED (kernel continuation
  WP1-G3).** Text clarification only; the names were already tabled by the WP1-G2
  entry below and this entry claims no new one. `PUBLICATION_MICRO_EDGE`,
  `_SLIVER_FACE` and `_MICRO_TOPOLOGY_UNKNOWN` now have real `refuse()` branches
  in `evaluate_publication_policy`, gated on four new publication-policy bounds
  (micro-edge count, sliver-face count, minimum edge length, minimum face width)
  that are ALL disabled at their default and that no operation enables, so the
  branches stay unreachable and nothing is emitted yet — the §7.2 paragraph moves
  from "reserved" to "implemented, not emitted" and names the gate that flips
  them. The detector behind the evidence was redefined in the same change
  (degenerate edges — sphere poles, cone apices — are counted separately instead
  of as micro edges, and the thresholds are absolute mm derived from the shape's
  own precision context instead of ratios to its bounding-box diagonal), which
  adds three ADDITIVE keys to the diagnostic `evidence` object:
  `degenerateEdgeCount`, `minimumEdgeLength`, `minimumFaceWidth`. No wire shape
  is removed or renamed and no fixture changes: `evidence` is an opaque bounded
  object to every reader, and the refusal branches remain unreachable. Kernelbench
  `digests.json` and `semantics.json` are unmoved — the `microTopology` block in a
  kernelbench result comes from `benchmark/DeepAudit.cpp`'s own collector, which is
  untouched, and `normalized_digest` excludes `diagnostics` entirely.
  **At enablement (G4) that second point stops holding, by a route that is easy to
  miss.** `deep_audit` records `productionAudit` as the boolean
  `ShapeEvidence::publishable()`, and that block *is* inside `normalized_digest`.
  `publishable()` evaluates the default `single_solid_policy`, so the moment a
  micro-topology bound is enabled by default anywhere that policy reaches, a row
  whose result trips the bound flips `productionAudit` from `pass` to `fail` and
  its digest moves — without one byte of the `microTopology` block changing.
  Whoever runs G4 must therefore diff BOTH, and name the affected rows explicitly.
- **2026-08-20 — §7.2/§7.6/§8 `diagnostics[].reasonCode`, a fine-grained
  publication-refusal reason (kernel continuation WP1-G2).** Every publication
  refusal today collapses to top-level `GEOMETRY_INVALID` plus prose, so nothing
  downstream can tell "your Boolean split the body in two" from "your fillet grew
  the tolerance past its budget" without parsing English. `reasonCode` is a new
  OPTIONAL ≤64-byte SCREAMING_SNAKE sibling of `code` on every `diagnostics[]`
  carrier (`planStep`, `perStepResults[]`, and §8 `error.detail.diagnostics`).
  Fourteen values ship, **1:1 with the `refuse()` branches of the worker's
  `evaluate_publication_policy`**, in branch order: `PUBLICATION_NULL_SHAPE`,
  `_AUDIT_ERROR`, `_BREP_INVALID`, `_NO_STRUCTURE_EVIDENCE`,
  `_UNSUPPORTED_TOP_LEVEL`, `_STRAY_TOPOLOGY`, `_TOO_FEW_SOLIDS`,
  `_TOO_MANY_SOLIDS`, `_NOT_SINGLE_SOLID`, `_NON_POSITIVE_VOLUME`,
  `_TOLERANCE_UNKNOWN`, `_TOLERANCE_BUDGET`, `_OPEN_MANIFOLD`,
  `_SELF_INTERFERENCE`. Three more — `PUBLICATION_MICRO_EDGE`,
  `_SLIVER_FACE`, `_MICRO_TOPOLOGY_UNKNOWN` — are RESERVED and deliberately
  **not emitted**: the Tier B evidence exists but no policy branch refuses on it
  yet. The ~16 op sites that previously returned a bare
  `fail(decision.code, decision.message)` now route through one
  `publication_refusal()` helper, so they additionally attach the **bounded
  `evidence`** they never carried (the same `ShapeEvidence` shape
  `INVALID_MODELING_INPUT` has always shipped) and their synthesized `stage` moves
  from `build` to `publication`. **§8 is unchanged**: `error.code` remains the
  closed taxonomy Rust parses into a fixed enum — an unknown value there fails the
  whole frame, which is exactly why the reason rides its own ignorable field. The
  worker's `bounded_diagnostic` allowlist (which REBUILDS every diagnostic before
  framing, dropping anything unnamed) is widened to admit `reasonCode`; the
  preview lane shares that same allowlist, so §7.6 preview/commit byte-equivalence
  now explicitly includes `reasonCode` **for the same candidate**, where the
  candidate includes its validation tier — a preview runs Tier A, so a Tier B-only
  reason legitimately differs between preview and commit, and that divergence is
  now machine-readable instead of invisible. Every existing fixture stays
  byte-valid under both subset matchers (a new KEY is additive; no pinned
  `diagnostics` array changes length). **Fixture bump:** one new file
  `protocol/fixtures/publication_refusal.ndjson`, registered as
  `canonical_publication_refusal`, verified non-vacuous — emitting a wrong
  `reasonCode` reds it at
  `result.perStepResults.[2].diagnostics.[0].reasonCode`. Kernelbench
  `digests.json` and `semantics.json` are unmoved: `normalized_digest` hashes a
  key-filtered result document and the fillet suites' diagnostics come from the
  `FILLET_*` vocabulary, not the publication decision.
- **2026-08-17 — §7.8 `ExportStep` carries body NAMES and per-face COLOURS
  (DI-5 W3); the app switches to AP242.** Three ADDITIVE optional args —
  `bodyNames` (`bodyId → string`), `bodyColors` (`bodyId → [r,g,b,a]`) and
  `faceColors` (`bodyId → { topoKey → [r,g,b,a] }`, u8 sRGB throughout) — plus
  three advisory result counts (`namedBodies`, `coloredFaces`,
  `unresolvedFaceColors`). All three args absent is byte-identical to the previous
  request, so no fixture moves (`protocol/fixtures/` carries no `ExportStep` flow).
  The worker now builds a real XCAF document and writes it with
  `STEPCAFControl_Writer` instead of the bare `STEPControl_Writer`, which could
  express geometry and nothing else — so every export silently dropped the body
  names and every face colour, including the ones an `ImportStep` had just brought
  in. Colours convert through the exact inverse of the import lane's `pack_srgb`,
  making `import(export(x))` identity on the colour bytes. Precedence per face,
  lowest first: worker-held import-derived colour, then `bodyColors`, then
  `faceColors`. **Face colours are keyed by `TopoKey` and RESOLVED RUST-SIDE** from
  the persistent `ElementId` the document stores, against the snapshot the export
  runs on; an id that does not resolve (a consumed face, or a §7.5 re-bind the
  ladder refused) is OMITTED and counted, never nudged onto a neighbouring
  ordinal. This is the one approved transient `TopoKey` in a request — it is never
  persisted. `schema` is now set under an `InterfaceStaticGuard` (the raw
  `SetCVal` leaked process-wide) and a value OCCT refuses is a loud recoverable
  `OP_FAILED` instead of a silent fallback to the default: OCCT 8.0.1's
  `write.step.schema` enum knows `AP214CD` / `AP214DIS` / `AP203` / `AP214IS` /
  `AP242DIS` and no `AP242IS`, so the app's `export_step_file` sends
  **`"AP242DIS"`** (was `"AP214IS"`).
- **2026-08-15 — §7.3 two ADDITIVE sketch constraint kinds: `HorizontalPoints`
  and `VerticalPoints`.** The kind count goes 18 → 20. Both take two POINT slots
  (owner+role `positions` accepted on either side) and carry no value;
  `HorizontalPoints` equates the two points' **y**, `VerticalPoints` their **x**,
  each removing 1 DOF. They exist because a frontend H/V alignment guide asserts
  a relation between two POINTS, which neither the line-only
  `Horizontal`/`Vertical` nor a zero-valued `HorizontalDistance`/`VerticalDistance`
  can express — the first constrains an entity, the second is a user-visible
  driving dimension. Purely additive: every previously authored constraint's
  bytes are unchanged and no fixture is rewritten; new per-kind snapshots were
  added. Enumerators are APPENDED in the C++ `ConstraintType`, so no existing
  enumerator value moves.
- **2026-08-15 — §7.3 `Extrude.ToNext` exact directional extremum.** The
  whole-profile boolean probe now reports the EXACT minimum of the intersection
  along the extrude direction, including extrema in edge and face interiors,
  instead of scanning the intersection's topological vertices. A curved first
  contact carries no vertex, so the vertex scan terminated LATER than the geometry
  does. The seated case (a sketch drawn on the target body's own face) is now
  stated explicitly — termination is the seated run's EXIT, which the vertex scan
  only reproduced by accident because a seat's vertices sat exactly on the sketch
  plane and were dropped by its epsilon filter. An unestablished extremum is
  UNKNOWN and refuses by name. Payload shape is unchanged.
- **2026-08-15 — §7.3 OffsetFace wire-contract strictness.** A present
  `faceIds`/`primaryFaceIds` that is not an array of non-empty strings is refused
  with `OFFSET_FACE_MALFORMED_FACE_IDS` rather than filtered; a present `inputs[]`
  must carry the normative slot count, and each typed slot's `primary.elementId`
  must match its paired id or the record is refused with
  `OFFSET_FACE_REF_MISMATCH`. Well-formed payloads are byte-identical, so no
  fixture moves.
- **2026-08-15 — §7.3 Revolve semantic-input strictness.** An unknown or
  non-string `booleanMode` is refused by name instead of falling back to
  `NewBody` (which minted a fresh body where a cut was asked for), and the axis
  sketch's solve result is checked before its endpoints are consumed — an
  unconverged solve can no longer place the revolution axis from stale seed
  positions.
- **2026-08-15 — §7.3 OffsetFace V2 primary intent.** Fresh records retain
  `faceIds` as the frozen full G1 closure and add `primaryFaceIds` as the non-empty
  user-picked subset, gated by `resultPolicyVersion:2`. This is the deterministic
  input imported-blend suppress/reconstruct/reblend needs; legacy absence remains
  readable and geometric guessing is forbidden.
- **2026-08-15 — §7.3 absent Pattern V1 writable-open migration.** Core
  rewrites absent-version Linear/Circular Pattern records to V2 before typed
  decode, retires their aggregate body/element/output cache, and seeds persisted
  NeedsRepair on every downstream record containing the old aggregate BodyId.
  No one-to-many child guess is allowed. Raw worker absence remains V1 for protocol
  compatibility; newer numeric versions remain losslessly round-trippable.
- **2026-08-15 — §7.2 body health + §7.3 Import quarantine.** Additive
  `bodyEvents[].health` carries `quarantined` only when final imported geometry
  remains invalid or unprovable after healing/scaling. Rust persists the state in
  `BodyMeta`; healthy omission stays byte-identical. Quarantined bodies remain
  view/export-capable but every modeling reference to them returns `OP_FAILED`
  with diagnostic `QUARANTINED_MODELING_INPUT`.
- **2026-08-15 — §7.3 Hole result policy V2.** Fresh authoring emits
  `resultPolicyVersion:2` and requires exactly one connected output solid;
  severing cuts refuse `HOLE_DISJOINT_RESULT`. Absent preserves the legacy
  split-host residual for old files; unsupported present versions refuse by name.
- **2026-08-14 — §7.3 `Extrude.ToNext` whole-profile termination.** The
  finite vertex-plus-centroid ray heuristic is replaced by a bounded boolean
  intersection of the target body with the complete forward profile sweep; the
  minimum positive projection of the intersection topology is the termination
  distance. Tiny interior contacts therefore cannot be missed. Payload shape is
  unchanged.
- **2026-08-14 — §7.3 Fillet geometric-proof hardening.** Production Fillet
  now uses the same neutral trimmed-domain measurement core as kernelbench:
  builder-history blend/support faces, measured section radius, and measured G1
  boundary tangency. Missing samples/boundaries are UNKNOWN and refuse commit;
  OCCT's assigned radius law and generated-face count remain supporting evidence,
  not the final semantic authority. The same gate adds a conservative output
  tolerance-growth ceiling derived from the input audit. Payload shape is unchanged.
- **2026-08-14 — §7.3 `Extrude.ToFace` bounded-face hardening.** V1 now
  proves full projected-profile coverage by the selected trimmed face and refuses
  laterally disjoint, smaller, or holed targets. Tilted/curved targets are refused
  until exact variable-height termination exists; the former constant-distance
  flat-cap substitution is no longer a successful operation. Payload shape and
  semantic-reference repair behavior are unchanged.
- **2026-08-14 — §7.3 `Extrude` draft semantic hardening.** Drafting is
  fail-closed: every eligible wall must be accepted, every wall must have a
  measurable successor at the requested angle, and V1 permits non-zero draft only
  on a single-direction Blind extrusion. This closes partial-application and
  raw-distance/end-condition ambiguity without changing payload shape; new stable
  diagnostic codes distinguish the refusal causes.
- **2026-08-14 — §7.3 `OffsetFace` semantic-resolution hardening.** The
  construction tolerance passed to OCCT no longer defines whether a requested
  edit exists. Effective changes below `0.001 mm` (including exact identities
  for Offset/Radius/Diameter/Total) are refused without a lifecycle event;
  they are never republished as unchanged `modified` bodies. Planar successors
  must preserve plane orientation as well as displacement, and all face samples
  used for anchors or semantic measurements are classified inside the trimmed
  domain. Payload shape is unchanged; Rust validation, worker execution, frontend
  authoring limits and the worker adversarial fixtures are the cross-track
  evidence for this semantic contract change.
- **2026-08-14 — §7.3 NEW op `Gear`** (Gear Generator G1). A fully parametric
  generated gear body: no sketch, no host, MINTS `body_<opId>` (D1) from a
  typed recipe block plus a placement that is EITHER a planar face (Hole's
  frozen-point semantics and its 1e-3 mm reprojection fence, axis = inward
  normal) or an explicit frozen frame. `recipe` selects which recipe block is
  non-null and every inactive key is spelled `null`, reusing Hole's
  conditional-block contract at all four trust boundaries rather than inventing
  a second one; `recipe` ∈ `involuteExternal` for now, and the key set is
  versioned by §7.3 rather than by any addon (ADR-0002 — typed variants, never
  free-form strings). Purely ADDITIVE: one new `opType` value, no existing
  payload changes shape, no existing caller changes.
  - Publication takes `single_solid_policy("Gear", TierB)` — the full audit
    including self-interference — because a generated profile is precisely
    where a bad parameter combination yields a plausible but self-intersecting
    solid. This is the second op family after Fillet/Chamfer to take the deep
    tier deliberately rather than by inheritance.
  - **Referenceability is narrowed on purpose**: the minted body root, the
    placement input and the optional BORE faces are referenceable; tooth
    flanks/tips/roots are NOT, and a promotion attempt is refused BY NAME. A
    tooth's identity changes with the tooth count, so binding a descriptor to
    one is the silent-wrong-bind case §10 exists to prevent — declaring the
    sub-geometry unreferenceable is the honest form of that rule, not an
    exception to it.
  - `helixAngleDeg` ≠ 0 and `doubleHelix` = true are **`UNSUPPORTED`** in this
    version (the Frenet sweep infrastructure is a later phase). The fields are
    present and round-trip so the payload will not change shape when helical
    lands — the same forward-compatibility posture `Sweep` already carries.
  No fixture bump is owed by this entry alone: the op adds files rather than
  moving any existing shape, and its own fixtures land with the worker path.
- **2026-08-14 — §7.2 the mate carve-out, written down.** The hardening entry below
  states that a `completed` stream "contains only `ok` rows"; `PlaceComponent` has
  always published an `ok` row carrying `planStep.needsRepair[]` when its mate could
  not re-seat. Both are deliberate and they were never reconciled in prose — the two
  programs landed a day apart. §7.2 now says explicitly that a published step MAY
  carry `needsRepair[]` **only** for a mate, never for a topological input it built
  from. No code changes on either track: Rust's `validate_prepared_stream` already
  accepted this shape, and the worker already emitted it. Documentation catching up
  to a deliberate design, not a contract change.

- **2026-08-13 — atomic publication and identity V3 hardening.** Plan streams are
  now strict ordered prefixes and malformed terminals are discarded before
  publication. Release builds verify a generated worker manifest and accept only
  the bundled sidecar. New sketches author `regionIdentityVersion:3`/`cell-v3`;
  V1/V2 remain frozen. `ResolveRefs` validates revision/body provenance. STEP
  conversion refuses exact canonical-order ties with `AMBIGUOUS_IMPORT_ORDER`.
  Prepared meshes obey advertised per-blob and aggregate limits.

- **2026-08-13 — resolver scoring version 3 history provenance.** History now
  unions and deduplicates `Modified()` + `Generated()` images. Multiple images
  remain confidence-gated; direct Modified lineage contributes `0.09`, below the
  locked `0.10` margin, so it cannot settle an otherwise tied pair. This prevents
  generated side topology from masking a descriptor-separated Modified successor.
  `scoringVersion` fixtures move 2 → 3; protocol and checkpoint policy axes do not.

- **2026-08-13 — §7.8 `ExportGeometry`: new OPTIONAL `union` arg** (Component
  Library WP-F1.2, spec §9, single-repo, both tracks land together). Purely
  ADDITIVE: absent/`false` is the pre-WP-F1.2 behavior byte-for-byte, and no
  existing caller changes. "Save as Component" refuses a body that bakes to more
  than one solid; the author's only recourse was to leave the dialog and rebuild
  the body. With `union` the dialog can offer the fuse in place, and it is the
  BAKE that fuses — not the document — so the author's own model is untouched
  and the fused solid exists only inside the component package.
  - The fuse is checked by RESULT, not by `IsDone()`: OCCT happily "fuses"
    disjoint solids into a compound of both, and writing that would move the
    one-solid failure to whoever places the component. Refused at the bake.
  - Pick-primary and split-into-several-components are NOT offered — each needs
    a solid-picking UI the authoring dialog does not have, and guessing which
    solid the author meant is exactly the substitution failure spec §0 forbids.
  - No fixture bump: `protocol/fixtures/` carries no `ExportGeometry` NDJSON.

- **2026-08-13 — §7.3 `PlaceComponent`: new OPTIONAL `mate.selfFrame`**
  (Component Library WP-F1.1, spec §2.1/§5, single-repo, both tracks land
  together). Closes spec §11's open item 4 ("components seat at their model
  origin"): an attachment's local basis now travels end-to-end — authored in
  `component.toml [attachments].<key>.frame`, frozen into the record at
  placement, and honored by BOTH placement solvers (the FE ghost in
  `placementSolver.ts` and the worker's regen re-seat in
  `ComponentMateSolver.cpp`, which stay a 1:1 port of each other and share
  their numeric test cases).
  - **Purely ADDITIVE.** One new optional field on an existing optional
    object; nothing is removed or retyped. Absent ⇒ the identity frame, and
    the worker short-circuits to the pre-WP-F1.1 code path rather than
    multiplying by identity, so every existing document lowers AND re-seats
    byte-identically (pinned by the unchanged `test_component_mate_reseat`
    cases plus an explicit byte-identity check in `test_component_mate_solver`).
  - **No fixture bump**: `protocol/fixtures/` carries no component-op NDJSON at
    all, so there is no recorded frame to move. When one is added it should
    cover both the framed and unframed mate.
  - Composition is `M = S ∘ F⁻¹` (seat transform ∘ inverse attachment frame) —
    see the `mate.selfFrame` bullet in §7.3 for the full definition.

- **2026-08-13 — §7.3 `PlaceComponent` / `DetachComponent`: three NEW
  registered `source.generatorId`s** (Component Library WP-F2, spec §6.2,
  single-repo, both tracks land together). **Purely ADDITIVE — no wire shape
  changes**: no field is added, removed or retyped, `source.params` was
  already an open map, every existing document lowers byte-identically, and no
  fixture moves.
  - Registered now: `iso15` (ISO 15 deep-groove ball bearing) · `nema17` /
    `nema23` (NEMA stepper motors), alongside WP-A1's seven fastener ids. The
    unregistered-id refusal is unchanged in kind; only the list it names grew.
  - `iso15` is keyed by `params.code` (`"608"`), not `params.thread` — the
    op layer now forwards EVERY string under `source.params` to the generator
    verbatim instead of naming three keys, so a future family keyed by
    something else needs no §7.3 change either. `params.length` gains an
    "absent vs. present" distinction so a motor can default to its own frame's
    body length rather than a screw's 20 mm; a length below the frame's
    minimum is refused, never clamped.
  - Seeded packages `onecad.std.iso15` / `.nema17` / `.nema23` ship with them
    (`SEED_VERSION` 2).

- **2026-08-13 — §7.3 `PlaceComponent` / `DetachComponent` `source.generatorId`
  is now DISPATCHED, and two stale §7.3 paragraphs corrected** (Component
  Library WP-A1, spec §6.2, single-repo, both tracks land together).
  - **Behavior change, deliberate and loud:** an unregistered `generatorId`
    now fails recoverably with `OP_FAILED` naming the registered ids. It used
    to build an ISO 4762 socket cap screw for ANY id — harmless while one
    family existed, a silent substitution (spec §0 invariant 4) the moment a
    second one did. Registered: `iso4014` `iso4017` `iso4032` `iso4762`
    `iso7089` `iso7093` `iso7380`. No document changes shape; no fixture
    moves; `iso4762` output is byte-identical (pinned by its exact-volume
    ctests, which is what made the extraction safe).
  - **Corrections to text that had gone stale**, both from P3 WP-3.1 landing
    without its §7.3 prose being updated (the §14 entry for that change was
    written; these two lines were not): `inputs[]` is documented as ALWAYS
    empty (it has carried no mate ref since WP-3.1), and the "not yet
    re-seated by the worker" paragraph is replaced by what actually ships.
    Documentation-only — no wire or code change in this entry.

- **2026-08-13 — §7.8 NEW verb `ExportGeometry`; §7.3 `PlaceComponent` /
  `DetachComponent` source kinds `embedded` + `document` IMPLEMENTED**
  (Component Library WP-3.2, spec §2.1/§4/§9, single-repo, both tracks land
  together). Additive on both counts — no existing document changes shape, and
  a `generator` source lowers byte-identically to before.
  - `ExportGeometry` is the missing inverse of `InspectStep`'s conversion lane:
    it bakes a body ALREADY IN THE SESSION into a §7.3 replay codec at a
    Rust-provided temp path. `GetBodies` (§7.6) is specified for BREP-out but
    has never been implemented, and its bulk-stream shape is heavier than the
    file hop every other §7.8 export already does; a component bake is a
    once-per-authoring operation, not a streaming one. The response echoes
    `codec`/`format` so a record's `brepFormat` pin is the version the worker
    actually wrote, never a Rust-side constant.
  - `embedded`/`document` were declared in this section from WP-0.2 but refused
    at the worker. They now resolve through the same readers `ImportStep` uses,
    from a wire-only `source.path`. The alternative — resolving a `document`
    component by REPLAYING its frozen `.onecad` at regen — was rejected: the
    worker is one-session-per-process, so a nested replay needs a second worker
    process AND the library folder still present at every regen, and spec §4
    requires a placed component to render with the library deleted. Baking at
    authoring keeps the geometry in the document, where the invariant needs it.
- **2026-08-13 — §7.2 ADDITIVE `planStep.matePlacement`; §7.3 `PlaceComponent`
  CORRECTIVE `inputs[]` — `mate.target` REMOVED** (Component Library P3
  WP-3.1, spec §5.5, single-repo, both tracks land together). The prior
  entry below (2026-08-12) put `mate.target` in `inputs[]`; this was
  correct only while the worker never resolved `mate` at all. The worker's
  generic `resolve_input_refs` pre-flight treats ANY unresolved `inputs[]`
  entry as blocking — genuinely correct for a face/edge an op structurally
  needs, but WRONG for a mate: an unresolvable target must still let the
  component publish at its frozen `placement` (spec: "never drop it, never
  silently move it"), not skip the op. Found tracing `wire_op_inputs` while
  building the Rust-side end-to-end regen test for the NeedsRepair path —
  `mate.target` now travels ONLY in `params` (unchanged) and is resolved
  entirely
  in-process by the worker's own `resolve_mate_reseat`, never through the
  wire `inputs[]` pre-flight. Persistent
  mate re-seating on regen: a `PlaceComponent` step whose `mate` resolves
  `AutoBind` through the ladder (worker-side, mid-`ExecutePlan`, so it sees
  SAME-TICK geometry — no new hashing hazard, since `params.mate` itself
  never changes and `history_prefix_hash` never needs to see the
  recomputed `placement` before executing) and moves past the worker's
  pinned reseat epsilon publishes with the new seat AND echoes it via this
  optional field; absent on every other step (byte-identical wire
  otherwise). Rust persists it as a derived, no-undo `placement` writeback
  (`document_runtime.rs::sync_mate_placements`, mirrors
  `sync_record_outputs`) — never a fencing input, never touched on
  `NeedsRepair` (the component publishes at its last frozen `placement`
  instead, per spec's "never drop it, never silently move it"). Worker:
  `worker/src/ops/ComponentMateSolver.h/.cpp` (a verbatim port of
  `src/modules/library/placementSolver.ts`'s WP-1.5 interactive-gesture
  math), `worker/src/session/ClassifyElement.{h,cpp}` (new in-process
  `classify_shape`, no wire round trip), `worker/src/ops/ComponentOp.cpp`
  (`resolve_mate_reseat` — cross-body-safe ladder resolution, VF-M7
  discipline: the target body is ALWAYS read from `mate.target.primary
  .bodyId`, never assumed to be the placed component's own body), threaded
  through `CandidateResult`/`emit_plan_step` in
  `worker/src/session/PlanExecutor.{h,cpp}`. Purely additive; no existing
  wire form changes.

- **2026-08-13 — §7.3 Pattern V2 lineage gains a cross-track fixture** (roadmap A6).
  No contract change: `circular_pattern_lineage.ndjson` pins the already-normative V2
  rules on the wire — `count-1` children named `body_<opId>:<k>`, the source preserved
  as instance zero with no lifecycle event of its own, and the `perStepResults`
  body-id set. The per-instance step angle (`angleDeg / count`) is geometry and is
  NOT asserted here; it stays pinned in `test_m6a_ops.cpp` and the frontend
  `patternPreview` unit test, because an NDJSON exchange carries nothing to measure
  it with. **No wire change; fixture ADDITION only.**

- **2026-08-13 — §7.5 `ResolveRefs` resolutions carry the snapshot echo they always
  specified** (roadmap A6, Rust + worker sign-off). The §7.5 text has required
  `{snapshotId, revision, refId, bodyId}` on every resolution since it was written,
  and neither the C++ worker nor the Rust stub emitted any of the three: Rust
  manufactured all of them app-side from its own state and validated nothing, so a
  resolution computed on an older snapshot was cached under a freshly minted key —
  the silent wrong bind the rule forbids. The worker now echoes them on every branch
  (`unchanged`, `autoBind`, `needsRepair`; `bodyId` only when a body was enumerated),
  the stub matches, and `wire::validate_resolve_refs_result` refuses a mismatched
  snapshot, a re-ordered `refId`, a wrong arity, or a missing echo. *Reason:* the
  contract was normative and unenforced; the fields are additive, so the frame shape
  and every existing top-level code are unchanged. **Fixture bump — 2 files:**
  `resolve_refs_snapshot_echo.ndjson` (new — both branches plus a stale-snapshot
  refusal) and `bind_element_ids.ndjson` (its `ResolveRefs` expectation now asserts
  the echo). Verified non-vacuous: dropping the `revision` echo in the worker reds
  `canonical_resolve_refs_snapshot_echo`.

- **2026-08-13 — §7.3 stable diagnostic codes for the Draft and zero-solid Boolean
  refusals.** Both previously returned a bare `OP_FAILED` with the reason only in
  the message, so a caller wanting to tell "no planar wall to draft" from "the
  kernel rejected the walls I offered" — or "your Cut consumed the target
  completely" from any other Boolean failure — had to match on message TEXT, which
  the diagnostics contract forbids. Adds `EXTRUDE_DRAFT_NO_PLANAR_FACE`,
  `EXTRUDE_DRAFT_NO_FACE_ACCEPTED`, `EXTRUDE_DRAFT_NO_CHANGE`,
  `EXTRUDE_DRAFT_BUILD_FAILED` (`stage:"build"`, evidence
  `{draft:{angleDeg,eligibleFaces,addedFaces}}`) and `BOOLEAN_EMPTY_RESULT`
  (`stage:"publish"`, evidence
  `{boolean:{operation,targetBodyId,toolBodyId,solidCount}}`). Diagnostic codes
  only — the §8 top-level code is unchanged, so this is additive on the wire and
  every existing fixture stays byte-valid. `boolean_empty_refusal.ndjson` is
  extended to assert the new diagnostic (verified to fail on a wrong code).

- **2026-08-12 — §7.3 NEW ops `PlaceComponent`/`DetachComponent`** (Component
  Library WP-0.2/WP-1.2, single-repo, both tracks land together). Instantiate
  a library component as a first-class placed instance, and drop a placed
  instance's library identity while keeping its cached geometry ("the honest
  break link", spec §3.1/§3.4). Both mint a NewBody (`body_<opId>`); a
  component resolves to exactly one solid in v1 (`single_solid_policy`).
  `PlaceComponent`'s `mate`, when present, is carried as a full semantic ref
  in `inputs[]` (absent ⇒ no inputs at all) but is READ, not yet re-seated —
  `placement` is the only transform this build applies; persistent
  mate-driven re-seating on regen is P3. `source.kind` ∈ `generator` |
  `embedded` | `document`; this build implements `generator` only (a
  HARDCODED ISO 4762 M6×20 SHCS solid, regardless of `generatorId` —
  table-driven per-generator dispatch is P2), the other two kinds refuse
  recoverably with `UNSUPPORTED`. `DetachComponent` is applied as an in-place
  `PlaceComponent → DetachComponent` op-type swap at the SAME `RecordId` (the
  Fillet⇄Chamfer swap precedent, newly sanctioned in
  `edit::session::op_type_edit_allowed`) — one-directional, no reverse swap.
  Spec §3.2/§3.3's `SetComponentParams`/`ReplaceComponent` are deliberately
  NOT wire ops (in-place edits of `PlaceComponent`'s own params instead) — see
  the `DetachComponent` entry above for the reasoning. Purely additive; no
  existing wire form changes. Worker:
  `worker/src/ops/ComponentOp.h/.cpp` (shared `resolve_source_and_publish`
  pipeline), dispatch in `worker/src/session/PlanExecutor.cpp`. Rust: 6
  mirror sites in `onecad-core::document::record` (`KnownOperation` enum +
  `KNOWN_OP_TYPES`, `element_refs_mut`, `op_type`, `derive_inputs`) and
  `edit::session` (`validate_place_component`/`validate_detach_component`,
  wired into both `add_operation` and `update_operation_params`), plus
  `worker::wire::wire_op_inputs` and `document_runtime::element_ref_input`
  (`src-tauri/src/`). No fixture yet — gated by `worker/tests/test_component_ops.cpp`
  (7 cases) and `src-tauri/tests/component_ops.rs` (3 cases incl. the swap
  through the real worker) rather than a `protocol/fixtures/*.ndjson` pin; a
  fixture lands once WP-1.3 gives the op family a non-spike consumer.

- **2026-08-12 — §7.5 NEW read-only verb `ClassifyElement`** (Component
  Library WP-0.1, single-repo, both tracks land together). Interactive
  surface/curve classification + a seatable frame (plane origin+normal,
  cylinder/circle axis+radius) for the placement/mate-snap solver's hover
  gesture. Addressed like `QueryElement` (`elementId` or `{bodyId, topoKey}`)
  but with no `snapshotId` — it always reads the current head, matching
  `QueryMassProperties`'s reasoning, since it is re-issued every hover frame
  rather than tied to one pick. Purely additive new verb; no existing wire
  form changes. Worker: `worker/src/session/ClassifyElement.h/.cpp`, dispatch
  in `worker/src/main.cpp`. Rust: `worker::wire::classify_element_args` /
  `parse_classify_element` (`crates/onecad-app/src/worker/wire.rs`), the
  `ElementQuery::classify_element(_by_topo_key)` trait methods
  (`crates/onecad-app/src/worker/mod.rs`), `WorkerManager` impl (`manager.rs`), the
  `#[tauri::command] classify_element` (`src-tauri/src/api/mod.rs`). No
  fixture yet — P0 gate is `src-tauri/tests/classify_latency.rs`'s p95
  measurement, not a wire-contract fixture; a fixture lands with WP-1.2 once
  the verb has a non-spike consumer.

- **2026-08-11 — §2, §7.2, §7.3 Pattern V2 publication/lineage policy.**
  `resultPolicyVersion` absent remains frozen V1. New records author literal `2`;
  other numeric values load/resave losslessly and execution refuses recoverably with
  `UNSUPPORTED_PATTERN_RESULT_POLICY_VERSION`.
  V2 non-fused Pattern preserves source as instance zero and creates only ordinal
  children for transformed instances. V2 fused Pattern modifies source in place
  and requires one connected result. This supersedes the M6a statement below that
  Patterns always mint one `body_<opId>`; that statement is V1-only. Additive
  parameter semantics and lifecycle behavior; legacy fixture bytes remain valid.

- **2026-08-09 — §7.5 internal `BindElementIds`; §7.3 typed Shell face refs**
  (REF-H0, cross-track sign-off in one repository). `AcquireElementIds`
  remains read-only and Rust remains the sole `ElementId` minting authority;
  promotion now completes only after snapshot-fenced, exact, idempotent, atomic
  installation into the authoritative worker-head partition. This makes a fresh
  id directly resolvable on the unchanged head instead of forcing descriptor
  fallback. `ShellParams.faces` add typed face evidence in lockstep with the
  retained `openFaces` ids; absent/empty `faces` preserves legacy bare-id
  behavior without synthesizing evidence. Additive version-1 contract refinement.
  `protocol/fixtures/bind_element_ids.ndjson` signs off the Rust parser and C++
  harness on face/edge/vertex direct hits plus invalid-batch rollback.

- **2026-08-09 — §7.2 ADDITIVE `checkpointFallbackReplay`; §13 lockstep note**
  (VF-M5, cross-track sign-off in one repository). Closes the residual left when the
  from-zero-replay gate was disabled: the hazardous lane is the regen executor's
  post-restore-failure fallback, and it is indistinguishable from an ordinary
  replay-from-0 in the plan, so the worker cannot infer it. Rust now declares it and
  the worker gates the §10 anchor-exact carve-out on that declaration alone. The
  ordinary edit lane now fails closed on descriptor ties; clean replays retain the
  bounded exact-anchor recovery described by resolver version 5.
  Omitted when false, so an ordinary plan's `args` are byte-identical to the prior
  text and **no bump is required for existing fixtures**. Evidence, split by what
  each artifact actually proves: the BEHAVIOUR is proven end to end by
  `src-tauri/tests/topology_rebind.rs` lane D (RED before this entry, green after)
  with the unchanged ordinary lane pinned beside it; the new canonical fixtures
  `protocol/fixtures/execute_plan_{ordinary,checkpoint_fallback}.ndjson` prove only
  CROSS-LANGUAGE PARSE AGREEMENT — that both tracks read the field and that a
  worker accepts a plan carrying it. They are not a second behavioural proof.

- **2026-08-07 — §7.3/§7.6 frozen Fillet/Chamfer tangent intent** (F2,
  cross-track sign-off in one repository). Added read-only `PrepareEdgeOp`,
  optional `tangentClosureVersion:1`, atomic batch promotion, exact-preview
  commit, contour deduplication, and structured closure-drift refusal. Legacy
  records remain byte-shape stable and execute seed-only behavior.

- **2026-08-07 — §7.3 constant Fillet execution hardened** (F1,
  cross-track sign-off in one repository). Constant-law assignment, contour
  deduplication, partial-result rejection, structural/self-interference audit,
  history-safe builder lifetime, and bounded `FILLET_*` evidence are now
  normative. No wire shape changed; no fixture bump required.

- **2026-08-07 — §6 OCCT fingerprint input made reproducible** (K0,
  cross-track sign-off in one repository). Primary worker builds require exact
  OCCT 8.0.1 from a caller-selected artifact. Fingerprints now include OCCT
  version, pinned source commit, normalized build options, build id, and OneCAD
  kernel-policy version. Per-operation `occtOptions` remain history-hashed.
  Existing wire shape is unchanged; no fixture bump required.

- **2026-08-07 — §7.2/§7.6/§8 structured failure diagnostics** (D1,
  cross-track sign-off in one repository). Failed `perStepResults[]` and preview
  `error.detail` may carry the same bounded diagnostic array; top-level error
  codes remain unchanged. Additive optional fields; legacy readers and missing
  arrays remain compatible. No canonical fixture bump required.

- **2026-08-06 — §7.3 NEW op `OffsetFace` (`op.offsetFace`) + §7.6 NEW read-only
  verb `PrepareOffsetFace`.** Cross-track sign-off recorded as
  **orchestrator-approved 2026-08-06 (single-repo, both tracks land together)**.
  Direct-modeling per-face offset (planar + cylindrical V1): params carry the
  Fillet-discipline `faceIds` + typed `inputs[]` refs (operative faces in stored
  order, Total `oppositeFaceId` ref LAST — slot order normative for the repair
  paths), `distance` interpreted per `distanceType`
  (Offset|Total|Radius|Diameter), mandatory `targetBodyId`, always `modified`
  lineage (never NewBody / fan-out). The operative set is FROZEN at authoring:
  `PrepareOffsetFace` computes the G1 tangent closure + Total opposite + current
  dims on a head copy and returns TopoKey EVIDENCE only (Rust mints, per
  Invariant 2); the worker never re-expands at regen. Kernel notes pinned by the
  Phase-0 spike (`worker/tests/test_offsetface_spike.cpp`): tangent
  auto-propagation ⇒ `chainMismatch` refusal, face history via the offset image
  (public `Generated`/`Modified` are face-empty), never-clamp + semantic
  postconditions (exact plane shift / coaxial radius), single-solid gate.
  Fixtures: `worker/tests/fixtures/executeplan_offsetface.ndjson` (new).

- **2026-08-05 — §7.2 DESCRIPTIVE: document the OPTIONAL `PlanPrepared.artifacts`
  terminal key.** Cross-track sign-off recorded as **orchestrator-approved
  2026-08-05 (single-repo, worker unchanged)**. **No wire change of any kind.** The
  C++ worker has emitted `result.artifacts.tessellate.meshes[]` (with the MESH1
  blobs in the terminal `resp`'s binary tail) since the `artifacts.tessellate`
  request rider shipped — `worker/src/session/PlanExecutor.cpp::attach_tessellate`.
  The §7.2 terminal block simply never described it, so what the worker sent was an
  undocumented extension that Rust discarded, then re-fetched body-by-body via
  `Tessellate` — every body tessellated twice per regen. This entry documents the
  existing shape, pins the two properties readers were already relying on
  implicitly (present iff the request carried the rider; **absent** on the
  idempotent cached re-return), and states the Invariant-7 reader rule: it is a
  cache fill, so any defect degrades to a `Tessellate` pull and never fails a plan.
  It also records the standing §5.2 tension — the worker inlines these blobs
  regardless of `chunkSize`; chunking that lane is the forward direction, and the
  reader-side ingest cap is the interim guard.
  **No worker change, no `protocolVersion` change, no fixture bump — 0 bytes move.**
  Rust-side consumer: `worker::wire::parse_plan_artifact_meshes` →
  `PlanPrepared.artifact_meshes` → `RegenExecutor` mesh sink → the runtime
  `MeshCache`, seeded strictly inside the same fencing guard that commits the
  snapshot (a superseded prepare caches nothing).

- **2026-08-04 — §7.4 ADDITIVE `BeginGesture.drag.{kind,entity,role,grab}` +
  `SolveDrag`/`EndGesture` `curves`** (SP-2 direct manipulation; cross-track
  sign-off recorded in `TODO.md` by the SP-2 gate). **Purely additive in BOTH
  directions; `protocolVersion` stays 1.** Requests gain four optional members on
  an object that was itself optional, and **an absent `kind` is defined to mean
  `point`**, so every request shape a caller can send today keeps its exact
  meaning. Responses gain one optional map that parses as `{}` when absent.
  Rationale: `positions` is a point-only channel, and a drag is not point-only.
  A `radius` gesture moves no point whatsoever; an `arcEnd` gesture reshapes an
  arc's radius and angles; and even a plain `point` drag propagates through a
  `Tangent` into a neighbouring curve's radius. The Rust `Arc` is
  `{center, radius, startAngle, endAngle}` with NO endpoint entities, so
  `apply_solved_positions` — which moves `Point` entities only — is structurally
  incapable of receiving any of that. The frontend seam is already documented as
  open (`src/ipc/sketchWireMap.ts`: arc `<id>.start`/`<id>.end` keys are unmapped
  and skipped, "coords go stale"); `curves` is what closes it.
  This also fixes a LATENT silent-revert defect that predates the kinds: a point
  drag propagating through a `Tangent` changes a radius in the worker's stored
  wire, Rust never learns of it, and the next `SketchUpsert` quietly reverts the
  geometry to the stale radius. `curves` is therefore emitted for EVERY kind, not
  only `radius`.
  The three degenerate guards (`MIN_GEOMETRY_SIZE` radius floor, `MIN_ARC_SWEEP`
  refuse-step-with-`partial`, `entityBody` targets advisory / solver-wins) are new
  NORMATIVE text, not new wire shape.
  **No fixture bump — 0 files.** No existing shape, id or byte moves: an absent
  `kind` reproduces the previous request byte-for-byte on the `point` path, and
  the NDJSON fixtures under `worker/tests/fixtures/` are **subset** matchers, so
  the extra `curves` key on a response is tolerated by construction — the same
  argument as the 2026-08-03 `bodyEvents[].rankKey` entry below.
  `protocol/fixtures/` (`hello` + `echo_error`) is untouched. A NEW fixture,
  `worker/tests/fixtures/sketch_gesture_kinds.ndjson`, covers the added kinds;
  the existing `worker/tests/fixtures/sketch_gesture.ndjson` stays
  **byte-identical** and is the back-compat regression for the absent-`kind`
  path.

- **2026-08-04 — §7.2 ADDITIVE `editedFrom` + §10 edit-scoped descriptor-tie veto,
  proportional anchor floor, `resolverVersion` 2** (HISTORY-HARDEN H6a, review
  finding B3; cross-track sign-off recorded in `TODO.md` by the HISTORY-HARDEN H6a
  gate). §7.2 gains ONE optional request field, `editedFrom` — the timeline step of
  the upstream content edit that triggered the regen. **Purely additive; absence is
  "no claim" and reproduces the previous behaviour exactly.** Only the edit lane
  sets it (`RegenToEnd(from)` with `from > 0`); open/import/recovery/undo/redo all
  request `RegenToEnd(0)` and every `RegenToStep(k)` preview omits it, and
  **`from == 0` is deliberately treated as ABSENT** — a from-0 replay is
  indistinguishable from a first-record edit, and claiming an edit there would veto
  every congruent-twin resolution and make a clean reopen un-resolvable.
  §10 changes the scoring POLICY in two ways, hence `resolverVersion` 1 → 2: (a) for
  a ref owned by a step **strictly after** `editedFrom`, auto-bind is refused when
  the assigned candidate and its best rival are within `0.02` in **descriptor-only**
  score (the anchor feature removed, the anchor having contributed) **AND** the
  winner is not **anchor-exact** — i.e. it no longer lies within `0.05 × ` the anchor
  scale of its stored anchor, measured to the SUB-SHAPE rather than to its centroid
  so that a feature sliding along its own axis is correctly read as "did not move";
  (b) the anchor-proximity scale floor `max(0.5 × bodyDiagonal, 1.0)` becomes
  `max(0.5 × bodyDiagonal, 1e-7)`, a divide-by-zero guard rather than a
  modelling-scale constant.
  The anchor-exact carve-out scopes the veto to the **DRIFT** class (a twin merely
  nearer to a stale anchor than the moved original). Without it the veto is a blanket
  post-edit refusal that regresses the flagship gesture — a fillet on a plain box,
  whose four vertical edges are exact descriptor twins, would NeedsRepair after every
  upstream edit. The **TELEPORT** case (an edit that parks an exact twin precisely at
  the stale anchor) remains an ACCEPTED, documented residual: it is locally
  undecidable at this rung and is reserved for the from-0 history rung, which has the
  lineage the descriptor stage lacks.
  Rationale: H5 measured that congruent twins tie EXACTLY in descriptor space, so
  the anchor decides. That is correct on a clean reopen — the anchor sits on its
  element — and wrong after an upstream edit, where the geometry moved and a twin
  can sit closer to the STALE anchor than the real element; the ladder then bound it
  and reported zero repairs (finding B3, the H5-B silent-wrong-bind class). The two
  cases are locally indistinguishable in the worker, so Rust — the only side that
  knows why a regen was requested — declares the context and the worker gates on it.
  The old `1.0 mm` floor separately made every sub-2 mm part un-resolvable by
  collapsing all anchor similarities towards 1.
  **Fixture bump — 2 files.** `worker/tests/fixtures/executeplan_needsrepair.ndjson`
  and `protocol/fixtures/resolve_refs.ndjson` (formerly under `worker/tests/fixtures/`) pin `scoringVersion` and move
  `1` → `2`. No shape, signature, id or geometry moves: the NeedsRepair payloads are
  otherwise byte-identical and both files are subset matchers. `protocol/fixtures/`
  (hello/echo only) is untouched, and no `policyVersions.resolverVersion` on the
  wire changes — §10 documents why the pinned axis and the reported `scoringVersion`
  are allowed to differ.

- **2026-08-04 — §7.5 `AcquireElementIds` MUST refuse a stale `snapshotId`**
  (HISTORY-HARDEN H4, VF-M3; cross-track sign-off recorded in `TODO.md` by the
  HISTORY-HARDEN H4 gate). **Additive semantics on an existing field — no wire
  shape change.** `snapshotId` has always ridden in the request and was ignored by
  the worker; it now gates the verb: present-and-not-head ⇒ `REF_UNRESOLVED`
  (`detail: {requested, head}`), absent ⇒ unchanged behaviour. Rationale: a
  `TopoKey` is a 1-based ordinal into `TopExp::MapShapes`, so a pick captured before
  a regen names a *different* face after it; resolving it anyway minted a
  persistent, op-referencable id for geometry the user never picked — the H5-B
  silent-wrong-bind class. Rust holds the primary gate (`DocumentRuntime::
  promote_selection` refuses against its own published head, skipping the check
  when the head is `0` — a cleared document publishes no worker snapshot id); the
  worker's is defense-in-depth for a drifted head.
  **No fixture bump.** No shape, signature or id moves; every existing caller
  already sends the head id (`worker/tests/fixtures/tessellate_acquire.ndjson`
  sends `snapshotId:1` against head `1`), and the NDJSON fixtures are subset
  matchers, so no golden file changed.

- **2026-08-03 — §7.2 ADDITIVE `bodyEvents[].rankKey` + §9 `reason:
  "ordinal-permutation"`** (WP-FIX W5, VF-B6; cross-track sign-off recorded in
  `TODO.md` by the WP-FIX gate). Purely **additive on both**. §7.2: an N-body op
  whose child ordinals are a geometric rank now publishes the quantized 5-tuple key
  `[volume, cx, cy, cz, faceCount]` it ranked each solid by; absence stays legal and
  means "no claim". §9: a fourth `reason` token, **Rust-seeded only**, plus a
  normative "tolerate unknown `reason`" rule for readers. Rationale: `body_<opId>:<k>`
  is stable in name but `k` is a geometric rank, so an edit that crosses two split
  pieces' rank order silently re-points `:0` at a different solid and every
  downstream ref re-resolves *cleanly* to the wrong body (H5-B class). With the key
  published, Rust detects the permutation at adoption and raises a deterministic
  `NeedsRepair` instead.
  **No fixture bump.** The ordinal assignment itself is byte-identical (the same
  `stable_sort` over the same `llround(v * 1e6)` lexicographic tuple — the key was
  always computed, it was just discarded inside the comparator), so no shape moves,
  no signature moves, and no `:<k>` id changes. The NDJSON fixtures under
  `worker/tests/fixtures/` and `protocol/fixtures/` are **subset** matchers, so the
  extra key on split-producing steps is tolerated by construction; no golden file
  changed.

- **2026-08-03 — §7.7 checkpoints are IN-SESSION ONLY** (WP-FIX W2, VF-B3;
  cross-track sign-off recorded in `TODO.md` by the WP-FIX gate). Doc-only
  clarification of an existing constraint: `RestoreCheckpoint` has always resolved
  `checkpointId` against the worker's in-session map, so a container-persisted
  checkpoint could only ever answer `restored:false` — costing container growth and a
  guaranteed replay detour, and (with a stale D1 known-op set) wedging the
  reopen→append regen entirely. The app therefore no longer WRITES the container's
  `checkpoints/` cache and ignores it on read; the section stays in the container
  format and readers must tolerate present-or-absent. **No wire shape changes, no
  worker changes — no fixture bump.**

- **2026-08-03 — §7.3 NEW op `Hole`** (WP-C T3; cross-track sign-off recorded
  2026-08-03). Simple/counterbore/countersink as one parametric feature on a
  planar face; frozen world `point` re-projected + fenced 1e-3; inward-normal
  axis; modified-host lineage; standards tables frontend-only (raw mm on the
  wire). Additive — **no fixture bump**.

- **2026-08-03 — §7.3 Chamfer `distance2` (two-distance chamfer)** (WP-C
  tranche 2; cross-track sign-off recorded 2026-08-03). Optional skip-none
  Chamfer-only field; deterministic reference-face rule (smaller resolved face
  ordinal); absent = equal-leg byte-identical; Fillet⇄Chamfer type-flip
  rejected while set (field-identity precondition of the sanctioned pair).
  Additive — **no fixture bump**.

- **2026-08-02 — §7.5 NEW read-only verb `QueryMassProperties`** (WP-C measure
  upgrades; cross-track sign-off recorded 2026-08-02). Exact GProp
  volume/area/centroid/principal-inertia for one body, density-free, no session
  mutation. Additive verb, no existing shape moves, fixtures untouched — **no
  fixture bump**.

- **2026-08-02 — §7.3 NEW op `TransformBody`** (WP-B W0 BODY-TRANSFORM;
  cross-track sign-off recorded 2026-08-02). Rigid multi-target placement with a
  frozen pivot, normative `T ∘ R` evaluation, modify lineage for `copy:false`
  (first body-level modify-lineage op — partition level-1 rebind + rigid
  `anchor` migration keep tracked elements exact with zero scoring), §2 N-body
  minting for `copy:true`, and the V1 edit-safety gate: transform param
  edit/suppress seeds `NeedsRepair` on downstream lineage refs (descriptor
  scoring against moved geometry admits congruent-decoy wrong binds — H5-B
  class; gate holds until anchor pick-frame compensation ships). Additive op,
  no wire byte moves, `protocol/fixtures/` untouched — **no fixture bump**.

- **2026-08-02 — MESH1 `FACE_COLORS` section (type 12, flags bit 4) + `xbf`
  import replay codec** (WP-A W4.5 XCAF fidelity; cross-track sign-off recorded
  2026-08-02). Plain BinTools `.brep` bytes carry NO XCAF attributes, so the
  brep replay lane would silently drop imported face colors and product names on
  every reopen — the conversion lane therefore moves to BinXCAF (`.xbf`,
  `sourceCodec: "xbf"`, additive enum value; `brep` stays valid), which
  round-trips shapes + names + colors through replay. Face colors reach the
  frontend per-tessellation via the additive MESH1 `FACE_COLORS` section
  (`protocol/mesh_format.md` §2/§4) — never as document state (TopoKey is
  snapshot-scoped; minting thousands of ElementIds for appearance would bloat
  the ladder surface). Additive on both surfaces: unknown section types MUST be
  skipped (mesh_format §3) and existing meshes carry no new bytes — **no
  fixture bump**.

- **2026-08-02 — §7.3 NEW op `ImportStep`; §7.8 `ImportStep` verb REMOVED,
  replaced by read-only `InspectStep`** (WP-A STEP-IMPORT; cross-track sign-off
  recorded 2026-08-02). The import is a **timeline op** executed inside
  `ExecutePlan` — the never-implemented §7.8 verb shape mutated the session
  outside a plan (no fence, no `historyPrefixHash` advance, invisible to
  full-replay regen, which would delete the imported bodies on the next regen)
  and could not stand. Op params are content-addressed (`sourceSha256` into the
  container's `imports/` section) + a versioned heal policy, with the byte
  `path` injected wire-only and non-hashed under the §7.8 temp-path rule.
  Body minting follows the widened §2 N-body ordinal rule with no `deleted`
  parent. Capabilities gain `op.importStep` + `io.step.import`. The §7.8 →
  `InspectStep` swap is the one **subtractive** delta and removes a verb no
  layer ever implemented or fixtured, so no shipped behavior moves and
  `protocol/fixtures/` is untouched — **no fixture bump**.

- **2026-08-02 — §2 + §7.2 `body_<opId>:<k>` widened from "boolean split" to
  "ordered children of any N-body op"** (WP-0 identity prerequisite; cross-track
  sign-off recorded 2026-08-02. Doc-only normative widening: no wire byte, verb,
  arg or result field moves and today's sole producer — the boolean split — is
  byte-identical, so **no fixture bump**.) Motivations: (1) the forthcoming
  multi-solid STEP import mints `created` children with NO `deleted` parent, which
  the old prose implicitly coupled; (2) §2 now states the single-vs-multi minting
  rule explicitly (one new body ⇒ plain `body_<opId>`; N > 1 ⇒ `:<k>`); (3) the
  ordinal domain is declared unbounded — the Rust core's former 256-ordinal
  `split_origin` recovery probe (a silent cross-process identity loss for k ≥ 256)
  was replaced by an exact derivation-time memo (`onecad-core` `document/body.rs`,
  non-wire change, regression-locked at k = 300).

- **2026-08-01 — §7.6 NEW read-only verb `ProjectFaceBoundary`**
  (SKETCH-ON-FACE W1a; cross-track sign-off recorded 2026-08-01.
  Additive verb: no existing verb, arg, result field or wire
  byte moves, and `protocol/fixtures/` is untouched, so **no fixture bump**.)
  This is the missing PRODUCER for the `referenceLocked` chain the entry below
  gave a contract but no author. It returns a picked planar face's boundary as
  2D primitives so Rust can mint locked sketch geometry from it.
  * **Read-only** (§7.6): no fence, no prepare/accept/discard, no element-map
    minting. It reads a copy of the head, exactly like the §7.5 identity verbs, so
    a stale or absent reference answers `present:false` rather than erroring.
  * **Addressing** (§7.6): `elementId` or `{bodyId, topoKey}` — the same pair
    `QueryElement` takes, but with one extra rung on the `elementId` branch
    (partition entry → `(bodyId, topoKey)` → sub-shape). `QueryElement` stops at
    the partition descriptor and never reaches a `TopoDS_Shape`; this verb must,
    so the rung is spelled out normatively rather than left implied.
  * **The plane is INPUT and AUTHORITATIVE** (§7.6): Rust owns the basis; the
    worker expresses every coordinate in it and never substitutes its own. The
    two-round-trip handshake — `frameOnly` for the kernel-exact `gp_Pln` frame,
    then the real projection in the basis Rust built from it — exists because a
    descriptor `center` is an axis-aligned bbox centre and sits OFF the face plane
    for a tilted face (a sliver at extrude time).
  * **Response-local refs** (§7.6): `points[].ref` is `p<N>`, 0-based, scoped to
    the one response. It is deliberately NOT an `ElementId` — Invariant 1 keeps id
    minting in Rust, and a read-only query mints nothing.
  * **Lossy fallback documented** (§7.6): unsupported curve types (B-spline,
    ellipse, …) degrade to a Line polyline of `fallbackSegmentsPerCurve` segments.
    Called out explicitly because the loss is permanent and invisible downstream.
  * **Determinism** (§7.6): the emission order (seed face → outer wire → holes →
    `BRepTools_WireExplorer` edges; points numbered by first use) is normative, so
    the response is byte-identical across fresh worker processes.
  * **Not changed**: every existing verb, `QueryElement`'s own contract, the
    §7.3/§7.4 sketch wire shapes, and the §8 error taxonomy (this verb uses only
    the existing `OP_FAILED` / `PROTOCOL_ERROR` codes).
- **2026-08-01 — §7.3 `entities[].referenceLocked` documented AND honored; §7.4
  region-detection exclusion narrowed to `construction` alone**
  (W0b host-face reference geometry; cross-track sign-off recorded 2026-08-01;
  additive optional field, emitted only when `true`, so **no existing wire byte
  moves and no fixture bump** — `protocol/fixtures/` carries no sketch payloads
  at all, it remains `hello` + `echo_error`).
  The flag existed in OneCAD-CPP on the base `SketchEntity` and the ported worker
  still carried all eight of its edit guards, but nothing ever SET it: the wire
  never spoke it, so every guard was dead code. This entry gives it a contract
  and makes the chain live end to end (Rust core → wire → worker → solver →
  frontend). **There are still ZERO producers** — the face-boundary projection
  that authors locked geometry lands in a later wave, so in practice every flag
  on the wire today is absent.
  * **Wire shape** (§7.3): optional bool on all five entity kinds, default
    `false`, **emitted only when `true`**. Synthesized child points inherit it;
    a point referenced by `p0Ref`/`p1Ref` keeps its own.
  * **Regions** (§7.3/§7.4): locked geometry **DOES** bound regions. This is the
    explicit contrast with `construction`, and §7.4's exclusion paragraph is
    narrowed to say `construction` is the only flag that drops an entity from
    loop detection. Region ids are untouched either way.
  * **Edits** (§7.3): readers refuse every geometry-mutating edit against locked
    geometry — removal (and its cascade), reposition, split, drag, `construction`
    flip — and refuse a translation of any set containing it outright rather than
    translating the free half.
  * **Constraints** (§7.3): a constraint of ANY kind may reference locked
    geometry. The oracle vetoed everything but `Fixed` here; that veto is
    REMOVED, because snapping a profile to the projected boundary is the entire
    purpose of the flag.
  * **Solver pins** (§7.3/§7.4): immobility moves from the veto to the solver.
    Every parameter a locked entity owns is pinned under the reserved INTERNAL
    tag `0` (the arc-rules contract: never blamed, never redundant), and the
    naive-dof fallback subtracts those equations the same way it subtracts the
    arc rules.
  * **Not changed**: any existing wire shape, any region id, the DOF of any
    sketch without locked geometry, and the `construction` semantics.
- **2026-08-15 — §7.3 `PointRef` generalizes from `Coincident` to EVERY
  point-taking slot; `CurvePosition` gains `Center`; the empty-role convention
  becomes normative** (SKETCH-V2 P3; **additive, no existing shape moves, no
  fixture bump** — `protocol/fixtures/` unchanged, and the new position fields
  are `serde(default)` + `skip_serializing_if`, so every constraint authored
  before this entry serializes byte-identically. Verified: `sketch_freeze` 4/4
  green with zero golden edits).
  This finishes what the 2026-08-01 entry started. Arc `Start`/`End` became real,
  addressable handles then, but only `Coincident` could NAME one: the Rust typed
  model carried `point*_position` on that variant alone (`sketch/constraint.rs`)
  and `wire_constraint` emitted `positions` only for it. Every other kind
  resolved an arc endpoint to null, and the frontend marshaller dropped it before
  the wire — so a user could apply a `Distance` to an arc endpoint, see the DOF
  not move, and get no error, no hint and no log.
  * **Generalized `PointRef`** (§7.3): a point slot is a point-entity id, or an
    owner id + a role naming a registered handle. Applies to `Coincident`,
    `Fixed`, `Midpoint`, `OnCurve`, `HorizontalDistance`, `VerticalDistance`,
    `Symmetric`, and `Distance` when a slot is a point.
  * **`Center` joins the role vocabulary** (§7.3), aligning it with §7.4's
    `drag.role` table, which has always carried `center`. One grammar, one string
    form: §7.4 `positions` keys and `SolveDrag.pointId` use the same handles.
  * **Empty role is normative** (§7.3): absent `positions` ≡ empty-string slot ≡
    "this slot IS a point entity". Previously implemented on both sides,
    documented nowhere.
  * **`OnCurve` disambiguated** (§7.3): `positions[0]` is the POINT's role,
    `positions[1]` is the curve position. Different concepts, one array.
  * **Reader obligation generalized**: an unregistered handle MUST fail loudly,
    never silently bind the owner. Lifted from the arc-only sentence.
  * **Not changed**: any entity wire shape, any region id, the DOF of any sketch,
    the internal arc-rules contract (reserved tag `0`), or the naive-dof
    deviation.
  * **Implementation note, not normative**: the C++ worker already resolved
    `positions[i]` generically for every kind (`WireSketch.cpp` `resolve_point`),
    so this was a Rust-side and frontend-side change — the worker gained test
    coverage, not code.
- **2026-08-01 — §7.3 an `Arc`'s START/END are real, addressable points;
  §7.4 naive-dof gains a −4-per-endpoint-bearing-arc term** (W0b arc-endpoint
  handles; **aligns the implementation with text this document has always
  carried, additive, no fixture bump** — `protocol/fixtures/` remains
  `hello` + `echo_error`).
  This entry makes two long-standing examples TRUE rather than aspirational: the
  §7.3 `Coincident` with `"positions": ["End","Start"]` over an arc, and the §7.4
  `SolveDrag` with `"pointId": "e3.start"`. Both previously failed — a reader had
  no `<id>.start`/`<id>.end` handle to resolve, so an arc-endpoint `Coincident`
  was rejected ("unresolved point handle") and the frontend marshaller dropped it
  before it ever reached the wire.
  * **Minted endpoints** (§7.3): a reader mints a `Point` per arc endpoint at its
    derived coordinate and registers `<id>.start`/`<id>.end`, mirroring the
    `<id>.center` contract. They are coupled to center+radius+angle by an
    INTERNAL arc-rules constraint (reference implementation: PlaneGCS
    `addConstraintArcRules` under the reserved tag `0`) — 4 parameters, 4
    independent equations, so `dof` is unchanged, and it must never surface in
    `conflicting[]` or as a redundant constraint. The arc's stored
    parameterization is untouched.
  * **Echo** (§7.3): a reader MUST echo whichever endpoint form the request
    carried — `start`/`end` coordinates OR `startAngle`/`endAngle`. Welded caps
    genuinely rotate under a solve, so echoing only center+radius would leave the
    producer holding angles the reader no longer has.
  * **Naive dof** (§7.4): the fallback count must subtract 4 per
    endpoint-bearing arc, since the coupling equations are not in
    `constraints[]`.
  * **Not changed**: the constraint wire shape (`positions` already existed and
    already meant this), the entity wire shape, and the DOF of any sketch without
    an arc. A `Coincident` with both positions absent/`Arbitrary` serializes
    byte-identically to before.
  * **Interop note, not normative**: welding a line endpoint to an arc endpoint
    makes an ENTITY-level `Tangent` between the same pair first-order degenerate
    (`distance(center, line) == radius` is then at a maximum, so its gradient
    vanishes on the manifold of the other constraints). PlaneGCS diagnoses such
    tangents as redundant. Producers authoring both should expect that; endpoint
    tangency as a distinct constraint kind is not modeled in V1.
- **2026-08-01 — §7.3 `Ellipse` is SUPPORTED on the solver lane (wire entity
  shape pinned); §7.4 naive-dof deviation + ellipse fragment note** (W3 ellipse
  backend; **additive entity type, no existing shape moved, no fixture bump**).
  `Ellipse` was pinned UNSUPPORTED by the 2026-07-20 entry, but the only thing
  actually missing was one branch in the worker's `WireSketch::translate` (and
  the matching arm in Rust's `wire_entity`, which skipped the variant to match):
  `SketchEllipse`, `LoopDetector`'s ellipse tessellation, `FaceBuilder`'s true
  `Geom_Ellipse` edge, the `RegionTable` signature (type-agnostic — loop edge
  tokens only) and the solver-unsupported naive-dof fallback all already existed.
  Because plan-time profile derivation (`ops/OpCommon.cpp`) shares that same
  translate, the one branch unlocks BOTH lanes: an ellipse now solves, forms a
  region, and extrudes.
  * **Wire shape** (§7.3): `{ id, type:"Ellipse", center:[cx,cy], centerRef?,
    majorR, minorR, rotation?, construction? }` — center INLINE exactly like
    `Circle` (the reader mints the center `Point` and registers `<id>.center`,
    so it is draggable); `rotation` in **radians**, optional, default `0`;
    `centerRef` extended to `Ellipse` on the return wire (historically informational inbound; solver policy 3 binds Point identity).
  * **Normalization echo** (§7.3): a reader MAY enforce `majorR >= minorR` (the
    reference `Sketch::addEllipse` swaps and adds π/2 to `rotation`) and MUST
    then echo the normalized triple, so a producer never re-sends parameters the
    reader does not hold.
  * **Naive-dof deviation** (§7.4): an ellipse is not registered with PlaneGCS
    (legacy parity — the OneCAD-CPP oracle solver has no ellipse binding), so an
    ellipse-bearing sketch reports statically-counted dof; redundancy goes
    unreported and `OverConstrained` means `count < 0`.
  * **Fragments** (§7.4): a PURE ellipse loop is exact (3-face analytic prism,
    volume π·a·b·h); an ellipse split by another curve falls under the existing
    chord-fragment V1 limitation like any arc.
  `Spline` REMAINS UNSUPPORTED. Core serde untouched (the `Ellipse` variant was
  already complete and golden-pinned). Worker + Rust + frontend sign-off. No
  canonical `protocol/fixtures/` bump — those payloads (`hello`, `echo_error`)
  carry no sketch entities — and every existing wire shape is byte-stable
  (region ids unchanged: pinned by worker `test_sketch_ellipse`). Fixtures:
  `worker/tests/fixtures/sketch_ellipse_upsert.ndjson` (naive dof 5, then 3 with
  a Fixed centre), `sketch_ellipse_regions.ndjson` (corpus `regions_ellipse`, one
  cell), `sketch_ellipse_gesture.ndjson` (drag `<id>.center`),
  `executeplan_ellipse_extrude.ndjson` (real-OCCT plan profile). Tests: worker
  `sketch_ellipse` (+ the corpus area oracle and the normalization echo) and Rust
  real-worker `sketch_regions.rs`, `sketch_edit.rs`, `wire_contract.rs`,
  `sketch_reentry.rs`.

- **2026-07-31 (b) — §7.3 `entities[].construction` documented AND honored; §7.4
  construction exclusion stated** (W1-A construction geometry; **additive
  optional field, no shape moved, no fixture bump**). The Rust producer has
  emitted `construction` on every sketch entity since the wire existed, but the
  worker's `WireSketch` hardcoded `false` and dropped it — so `LoopDetector`'s
  construction filters were dead code and a closed construction rectangle still
  published a region and still extruded. The worker now reads the flag
  (absent ⇒ `false`) and honors it on BOTH consumers of loop detection
  (`SketchRegions` and plan-time profile derivation); synthesized child points
  (inline line endpoints, arc/circle centers) inherit their parent's flag.
  Construction geometry remains fully solved. Core gains
  `SketchEditOp::SetEntityConstruction` to flip one entity's flag. Worker + Rust
  + frontend sign-off. No fixture bump: no canonical `protocol/fixtures/` payload
  carries sketch entities, and every non-construction region id is byte-unchanged
  (signatures derive only from loop edge ids — pinned by worker
  `test_sketch_construction` and `src-tauri/tests/sketch_construction.rs`).

- **2026-07-31 — PREVIEW wave: §7.6 `PreviewOp` now exercised by ALL op types**
  (Revolve/Fillet/Chamfer/Shell/Boolean joined Extrude). **No wire change** — the
  verb, envelope, and op payloads were already generic; this entry records that
  the "preview callers MUST NOT maintain a second ad-hoc mapper" rule is now
  enforced client-side by a single shared builder table (`previewOps.ts`
  `OP_BUILDERS`, mirrored by the Rust lowering-equality test over all six
  opTypes) and proven per-op by real-worker preview==commit volume tests
  (`preview_revolve.rs`, `preview_edge_shell.rs`, `preview_boolean.rs`, worker
  `test_preview_op` cases 12–14 incl. a pre-cancelled-token `CANCELLED`
  terminal). No fixture bump (no shape moved).

- **2026-07-29 (b) — §8 new error code `STALE_PREVIEW`; §7.4 fail-closed partial
  triangulation + chord-limitation note; §7.3 `ToNext` binds bounded faces**
  (EXTRUDE-REGION-PARITY hardening; worker + Rust + frontend sign-off, no fixture
  bump — error path + op semantics only, no canonical fixture carries them).
  `PreviewOp` stale-base rejection now carries `error.code:"STALE_PREVIEW"` so
  Rust routes on the code instead of sniffing message text. A stalled ear clip
  fails the `SketchRegions` request instead of publishing partial material.
  `ToNext` resolves the extrude distance against bounded faces the profile
  actually reaches (rays from profile vertices + centroid); the legacy
  nearest-ray-PLANE rule could bind a face plane the profile never crosses.
  Intersection-fragment chord approximation documented as a V1 limitation.

- **2026-07-29 — §7.4 selectable planar cells + collision-safe region identity;
  §7.6 canonical preview lowering** (EXTRUDE-REGION-PARITY; worker + Rust +
  frontend sign-off). `SketchRegions` and modeling profile lookup now consume one
  solved region table. Every bounded cell is selectable, complete material
  boundaries (including holes/intersection fragments) participate in identity,
  duplicate canonical ids are fatal, and legacy outer-only ids resolve only
  when unique. Required holes fail closed. `PreviewOp` receives the same
  canonical worker operation form as `ExecutePlan`; missing explicit region/body
  bindings may no longer fall back. The worker sketch-region fixture and
  cross-layer non-first-region preview/commit tests cover the changed semantics;
  no existing canonical `protocol/fixtures/` payload carried these shapes.

- **2026-07-26 — §7.6 new verb `PreviewOp`** (MODEL-OPS W3; **additive — a new
  verb, no existing shape changed, no fixture bump**). Before it, the "exact"
  drag-time mesh was synthesized CLIENT-SIDE by the same function the mock client
  uses, so a `Cut` preview never subtracted and Revolve/Fillet/Shell had no
  preview at all — the commit could produce something the preview had never
  shown. The verb runs the candidate op through the same executor a real plan step
  uses, over a throwaway copy of the head, and returns MESH1 for only the bodies
  it touched. Its load-bearing guarantee is that it is invisible to fencing: no
  fence, no prepare, no accept, no scratch, head tokens unchanged. Kernel lane
  (OCCT stays single-writer); in-flight bounding is the caller's job.
  [§7.6](#76-geometry).

- **2026-07-26 — §7.3 `plane.kind: "custom"` provenance documented** (MODEL-OPS
  W2; **text-only, NO wire change, no fixture bump**). A sketch's wire `plane`
  carries only a resolved basis; the ATTACHMENT that justifies it
  (`world` / `datum` / `hostFace`) is core-owned state that never crosses the
  wire, and `plane_kind_str` collapses both non-world attachments to `custom`.
  That was already true and already implemented on both sides
  (`WireSketch::parse_plane` has always accepted an arbitrary custom
  origin/xAxis/yAxis/normal) — it simply had no producer until sketch-on-face
  landed, and no prose said where a `custom` basis legitimately comes from.
  Recorded now so a reader does not mistake `custom` for "unknown/legacy".
  [§7.3](#73-operation-payloads).

- **2026-07-26 — §7.4 `previewTriangles` now SUBTRACTS holes** (MODEL-OPS W0;
  **behavioural change to the fill, no wire-shape change, no fixture bump** —
  canonical fixtures carry no hole-bearing region). The solver lane previously
  ear-clipped a region's outer loop only, so a region with a hole was served as a
  solid fill while `FaceBuilder` built (and the kernel extruded) a face WITH the
  hole. The drag preview therefore disagreed with the committed solid, and a
  click inside a hole hit-tested as the enclosing region. Holes are now merged
  into the outer loop with bridges and the whole thing ear-clipped
  (`worker/src/loop/PolygonFill.cpp`). Two normative consequences: `vertexCount`
  now spans the outer loop plus every subtracted hole's vertices; and a
  producer's bridge segments MUST stay shared by two triangles, since consumers
  recover the extrusion rings from single-use-edge topology. Additive optional
  `previewTriangles.holesSubtracted` reports how many holes were actually
  removed (a lower value = degraded fill, never a corrupt one).
  [§7.4](#74-sketch--solver-lane).

- **2026-07-26 — §7.3 profile-binding prose corrected to match every shipped
  layer** (MODEL-OPS W0; **text-only, no wire change, no fixture bump**). The
  Extrude and Revolve payload blocks documented the sketch profile as a
  `SketchRegion` semantic ref in `inputs[]`. No layer has ever produced or
  consumed that: Rust's core holds a typed `profile {sketchId, regionId}`, the
  wire layer flattens it (`wire.rs lift_profile_to_params`), and the worker reads
  flat `params.sketchId`/`params.regionId` (`OpCommon.cpp build_profile_face`).
  A `regionId` is content-addressed identity (§7.4) and needs no anchor/intent
  evidence, so the semantic-ref/ladder machinery does not apply to it. The prose
  now states the flat form as normative and records what `inputs[]` genuinely
  carries (ToFace target face, fillet/chamfer edges, shell open faces).
  [§7.3](#73-operation-payloads).

- **2026-07-22 — §7.2 split-child wording aligned with shipped M5a/W3 behavior**
  (MODEL-HARDEN review fix; **text-only, no wire change, no fixture bump**). The §7.2
  `bodyEvents` normative prose still said a split's surviving child keeps the parent id
  and that split children `body_<opId>:<k>` were "deferred" — contradicting the shipped
  M5a (2026-07-19) + Revolve-parity (2026-07-22) behavior, where a boolean split
  **deletes the parent** and mints `created` children `body_<opId>:<k>` in the same
  `planStep`. The prose now describes the shipped grammar (deleted-parent event +
  created-child events; single-solid results emit `modified` on the preserved target).
  Adoption rules are unchanged (D1 — known `opId`, contiguous ordinals, uniqueness).
  No `protocolVersion` change; the wire form and fixtures are untouched (fixtures carry
  no split payloads). [§7.2](#72-regen--executeplan), [§2](#2-identifier--scalar-types).

- **2026-07-22 — Revolve boolean-mode multi-solid results split into deterministic
  `body_<opId>:<k>` children** (MODEL-HARDEN W3 worker parity fix; **orchestrator
  sign-off 2026-07-22** — fixture assessment verified: no revolve/ExecutePlan payloads
  in canonical fixtures, no bump). [§7.2](#72-regen--executeplan),
  [§2](#2-identifier--scalar-types). `RevolveOp` previously committed a boolean result
  with a direct in-place `bodies.create(target_id, …)`, so a Revolve `Cut` that
  bisected a body kept two disconnected solids under **one** body id — asymmetric with
  `Extrude`/`Boolean`, which already fan out via `publish_boolean_result`. The revolve
  boolean tail now calls the SAME `publish_boolean_result(ctx, op_id, target_id,
  br.shape, builder.get(), out)`: a single-solid result modifies the target in place
  (BodyId preserved), a multi-solid result deletes the parent and mints ordered
  children `body_<opId>:<k>`. The M5a minting / adoption / derived-uuid contract (the
  2026-07-19 entry below) applies **verbatim** — adoption keys on plan op ids and is
  op-agnostic, so there is **no Rust change**. The NewBody path is unchanged. *Tests:*
  worker `test_revolve_split` (in-process 360° revolve `Cut` — an annular disc slab cut
  clean through a box → 2 deterministically-ordered children, exact volumes 8000 / 8800,
  ids stable across a replay). **No canonical `protocol/fixtures/` change** — the
  fixtures carry no `ExecutePlan` / revolve / multi-solid-boolean payloads (verified:
  only `hello` + `echo_error`), so there is nothing to bump per
  [§13](#13-versioningchange-policy); this is a truthful widening of an existing split
  rule, wire-compatible (`protocolVersion` stays **1**).

- **2026-07-21 — Per-constraint conflict ids on every solve surface**
  (SKETCH-HARDEN W1; **orchestrator SIGNED OFF** after independent adversarial
  review APPROVE-WITH-FIXES — fixes applied: unconditional endGesture conflict
  write-back, clean-sketch emptiness pinned in `sketch_conflicts.rs`).
  [§7.4](#74-sketch-solver-lane).
  `SketchUpsert` and `EndGesture` results now carry `conflicting: string[]` — the
  constraint ids PlaneGCS reports as mutually unsatisfiable — matching the field
  `SolveDrag` already emitted, so the conflict id set is available on *every* solve
  surface (upsert, drag, end-gesture, and the Rust session-enter DTO that threads
  the `SketchUpsert` list through). **Additive + optional**: an absent field parses
  as `[]` — all parsers tolerate the missing/unknown key (Rust `str_array` defaults
  empty; the frontend types it `conflicting?: string[]`; the C++ subset-matcher
  fixtures tolerate presence-only). The tauri client maps the backend constraint
  uuids back to frontend constraint ids (unknown ids dropped). No `protocolVersion`
  bump (still 1 — pre-implementation contract refinement). Fixtures:
  `worker/tests/fixtures/sketch_conflicting.ndjson` (upsert + SolveDrag + EndGesture
  each assert a non-empty `conflicting`), `sketch_upsert.ndjson` (clean sketch ⇒
  empty `conflicting`). No canonical `protocol/fixtures/` change.
- **2026-07-20 — Solver lane emits the full §7.4 status vocabulary:
  `OverConstrained` state + `redundant` drag status** (AC-USABILITY W-WP1;
  orchestrator SIGNED OFF). [§7.3](#73-op-payload-schemas-vertical-slice),
  [§7.4](#74-sketch-solver-lane). The C++ worker now surfaces PlaneGCS
  **benign, DOF-preserving redundancy** (redundant constraints that remove no
  DOF — e.g. a duplicate dimension) that earlier revisions collapsed into
  `FullyConstrained` (the "documented deviation" citing corpus g is retired —
  the redundant system IS what §7.4 means by `OverConstrained`).
  `SketchUpsert`/gesture `state` gains the 4th value with priority
  `Conflicting > OverConstrained > FullyConstrained > UnderConstrained`;
  `SolveDrag`/`EndGesture` `status` gains `redundant` with priority
  `conflicting > redundant > success`, derived from the redundancy diagnosed
  once at `BeginGesture` (not the drag-polluted per-solve result). New
  `Sketch::hasRedundantConstraints()` accessor mirrors `isOverConstrained()`.
  Rust dto (`SketchSolveStatus::OverConstrained`, free-string drag status) +
  frontend `isConflictStatus` already parse both — worker-emission fix, no
  wire-shape/key change (byte-stable envelope). Also pins Ellipse/Spline as
  solver-lane `UNSUPPORTED` (§7.3). No canonical `protocol/fixtures/` change.
- **2026-07-20 — Solver-lane return wire: optional `centerRef` on Circle/Arc +
  Angle radians units note** (AC-USABILITY F-WP-S0; orchestrator SIGNED OFF).
  [§7.3](#73-op-payload-schemas-vertical-slice). `enter_sketch`/`get_sketch`
  return-wire Circle/Arc entities carry an optional `centerRef` (backend
  center-point uuid) alongside the inlined `center` coords, so re-entry
  hydration can re-own child points (fixes orphaned-Point hydration and makes
  a reopened circle/arc center draggable). Additive + optional: absent on
  legacy producers, ignored on the inbound wire, core serde untouched, no
  fixture change. Angle `value` documented as radians on the wire (UI converts
  deg↔rad at the boundary — fixes the silent degrees-as-radians defect).
- **2026-07-19 — M6a: breadth ops Shell / LinearPattern / CircularPattern /
  MirrorBody implemented (worker + Rust wire)** (§7.3; **orchestrator sign-off
  PENDING**). [§7.3](#73-op-payload-schemas-vertical-slice), [§8](#8-error-taxonomy).
  Additive extension of the §7.3 op catalogue: four op payload schemas derived
  1:1 from the Rust serde param shapes (`onecad-core` `ShellParams` /
  `LinearPatternParams` / `CircularPatternParams` / `MirrorBodyParams` — the wire
  truth). `opType` now also accepts these four; **`Loft`/`Sweep` remain
  `UNSUPPORTED`** ([§8](#8-error-taxonomy) table updated). The worker ports the
  OneCAD-CPP `RegenerationEngine` construction verbatim (Shell:
  `BRepOffsetAPI_MakeThickSolid::MakeThickSolidByJoin` with a **negative** offset;
  patterns: `BRepBuilderAPI_Transform` + chained `BRepAlgoAPI_Fuse` or a compound,
  step angle `angleDeg/count`; mirror: `gp_Trsf::SetMirror`). At M6a, **Shell**
  replaced its body (Modify lineage; OCCT history → partition) and resolved
  open-face refs, originally frozen as bare ids, via the partition-tracked binding
  or the [§10](#10-resolution-ladder) ladder — a face that resolves via neither ⇒
  NeedsRepair ([§9](#9-needsrepair-payload)). This historical bare-only shape
  remains the legacy empty-`faces` case; the 2026-08-09 REF-H0 entry supersedes it
  for new authoring with typed lockstep evidence.
  **V1 Patterns/MirrorBody** mint ONE new `body_<opId>` (NewBody lineage; source
  preserved; empty `elementMapDelta`). Pattern V2 is superseded by the 2026-08-11
  entry above. No `protocolVersion` bump (still 1 —
  pre-implementation contract extension). Fixtures:
  `worker/tests/fixtures/executeplan_linearpattern.ndjson` (full apply),
  `worker/tests/fixtures/executeplan_shell.ndjson` (bare-ref → NeedsRepair). No
  canonical `protocol/fixtures/` change. Tests: worker `m6a_ops` (exact box
  arithmetic — shell 4112, patterns 30000, mirror 20000, guards, NeedsRepair) +
  Rust `src-tauri/tests/breadth_ops.rs` (real-worker exact volumes, determinism
  across two processes, upstream-edit re-run).
- **2026-07-19 — M5a: SaveCheckpoint/RestoreCheckpoint implemented (worker-retained,
  in-session); mesh export (ExportStl/ExportObj) shipped** (§7.7/§7.8;
  **orchestrator-approved 2026-07-19 for the §7.7 divergences**). [§7.7](#77-checkpoints),
  [§7.8](#78-io). **Checkpoints.** `SaveCheckpoint` serializes the session head
  (per-body BREP via **BinTools** + the 3 signatures + `historyPrefixHash`) into the
  resp binary tail AND **retains the head in-session** (keyed by step); Rust stores the
  bytes + parsed envelope metadata and persists them into the `.onecad` container's
  `checkpoints/` layout. `RestoreCheckpoint` **rolls the in-session head back** to the
  step (fenced on `workerEpoch`; a stale `expectedHistoryPrefixHash` ⇒
  `driftDetected`). The Rust `WorkerManager` reconstructs the base `BodyRegistry` +
  `ElementIndex` from the stored artifacts (executor seeds scratch from the immutable
  checkpoint, review F3); the planner selects a compatible checkpoint at/below the
  dirty floor so a post-checkpoint edit regens **incrementally**. Determinism proven:
  an incremental regen (RestoreCheckpoint + incremental plan) yields a head
  byte-identical to a from-0 replay (`src-tauri/tests/checkpoints.rs`).
  ***Divergences to sign off:*** **(a)** the artifact blobs ride **inline in the resp
  tail** (`bin` sections), NOT on the bulk lane / `streamId` the §7.7 example shows —
  sound for the small V1 artifacts; **(b)** restore is **in-session only** — the OCW1
  request path carries no binary, so RestoreCheckpoint cannot re-ship BREP; a worker
  that no longer retains the step (post-restart, post-reopen) reports `restored:false`
  and the executor **replays from 0** (Invariant 7 — the cache degrades to replay,
  never a wrong result). The checkpoint bytes ARE persisted to the container for a
  future cross-restart restore (transport request-binary is the follow-up);
  **(c)** the persisted `elementMapPartition` is a **placeholder** JSON (the in-session
  restore uses the retained partition) and the container form stores the whole
  `CheckpointArtifacts` as JSON (BREP bytes inline) rather than split json/bin — size
  inefficiency, sound. A minor **latent bug fixed:** the Rust `wire_op` omitted
  `stepIndex`, so the worker used the execution-order index; harmless for from-0 plans
  (exec index == step index) but wrong for the incremental plans checkpoints enable —
  now sent per [§7.3](#73-op-payload-schemas-vertical-slice).
  **Mesh export.** `ExportStl` (`{path, bodyIds, binary, lod}` → `{written, bytes,
  triangleCount}`) and `ExportObj` (`{path, bodyIds, lod}` → `{written, bytes}`) reuse
  the worker's tessellation (`tess::tessellate_raw`, same BRepMesh params/winding as the
  viewport mesh ⇒ the STL triangle count equals the tessellation), binary+ASCII STL and
  ASCII OBJ. stdout-hygiene asserted (`test_wp6_meshexport`). Fixtures:
  `worker/tests/fixtures/export_mesh.ndjson`, `checkpoint_roundtrip.ndjson`. No
  canonical `protocol/fixtures/` change.

- **2026-07-19 — M5a: boolean split children `body_<opId>:<k>` are minted, adopted +
  fenced; the Rust `BodyId` is a deterministic derived uuid** (D1 extension;
  **orchestrator-approved 2026-07-19**). [§2](#2-identifier--scalar-types), [§7.2](#72-regen--executeplan).
  When a Boolean op — or a boolean-mode **Extrude** or **Revolve** (any non-NewBody
  mode: `Add`/`Cut`/`Intersect`; the split fires whenever the boolean result is
  multi-solid, in practice a `Cut`/`Intersect` that bisects a body) — yields
  **multiple solids**, the worker deletes the parent (and, for a standalone Boolean
  op, the consumed tool body) and mints a deterministic child `body_<opId>:<k>`
  per solid, ordered by a **quantized geometric key** (volume, then centroid x/y/z,
  then face count, at 1e-6 — never unordered `TopExp` iteration), emitting a `Created`
  `bodyEvent` per child. (Extrude gained this at M5a via `publish_boolean_result`;
  Revolve at MODEL-HARDEN W3 — see the 2026-07-22 entry.) Rust **adopts** them at `AcceptPrepared` (`validate_created`):
  the wire id parses to `(opId, k)`, `opId` must be a **known op in the plan**, the
  per-op ordinals must be **contiguous from 0**, and the id must be **unique** (else
  `PROTOCOL_ERROR`, discard). **Rust-side representation (flagged for sign-off):**
  `BodyId` is a `Uuid` newtype, so a `:<k>` child cannot reuse the opId uuid; it maps
  to a **deterministic derived uuid** = first 16 bytes of `SHA-256("onecad.body.split.v1:"
  ‖ "<opId>:<k>")` (a uuid5-style stable hash — `uuid`'s `v5` feature is off; `sha2` is
  already a dep; the derivation lives in `onecad-core` so both the wire layer and the
  registry share it). The derivation is one-way, so the wire layer keeps a small
  **interner** `derived → "body_<opId>:<k>"`. **Cross-process persistence (orchestrator
  review fix):** the interner alone is only warm within the minting process, but a
  from-0 replay compiles the WHOLE plan *before* the worker re-mints anything — so a
  downstream op that references a persisted split child (e.g. a Cut targeting `:1`)
  would, on reopen in a fresh process, render a bare derived uuid the worker never
  minted (`REF_UNRESOLVED`). Fix: the core `BodyMeta` carries an **additive**
  `splitOf: {op, k}` (serde `skip_serializing_if=None` ⇒ non-split documents are
  byte-identical; `schema_freeze` stays green), populated at adoption/fold time and
  persisted in `document.json`; `DocumentRuntime::open` (and checkpoint restore, via the
  open path) walks the registry and **re-interns every split entry before any plan
  compiles**. (A split child can only be *referenced* by an op added AFTER a regen
  created it — you cannot select a body a not-yet-run op will mint — so within one
  session the interner is warm at compile time; the persisted `splitOf` covers the
  reopen.) The mapping stays deterministic + replay/persistence-stable: the document
  stores the derived uuid and a from-0 replay re-mints the SAME id.
  *Divergence to sign off:* the §2 note called split minting "deferred to W-WP6" and
  said BodyIds "DOES NOT embed BodyId"; this ships the split-child id form and the
  derived-uuid representation (an implementation choice §2 did not pin — §2 only fixed
  the *wire* string `body_<opId>:<k>`, which is honored exactly). On a split, the
  parent's referenced-element partition entries are **dropped** (a rebuildable
  ID-on-demand cache; a later ref re-mints against a child or NeedsRepairs) — no
  confident 1:1 child assignment exists. *Tests:* worker `test_wp6_split` (in-process
  bisecting Cut → 2 ordered children, exact volumes, ids stable), Rust
  `wire_contract::boolean_split_children_adopted` (real worker, 2 children adopted,
  volumes 7500 each, ids stable across replay), `validate_created` unit tests
  (contiguity / unknown-op / collision). No canonical `protocol/fixtures/` change (they
  carry no multi-solid boolean).

- **2026-07-19 — M4a: ResolveRefs `autoBind` returns `elementId` in its own slot;
  `topoKey` is evidence** (code-to-spec; **orchestrator-approved 2026-07-19**).
  [§7.5](#75-element-identity), [§9](#9-needsrepair-payload). The worker's
  `ResolveRefs` `autoBind` resolution now carries the **Rust-minted `elementId`** in
  the [§7.5](#75-element-identity) `elementId` slot (**empty** when the resolved
  element is not yet in the partition — a dry run binds nothing, so Rust would mint at
  real bind time) and the bound `topoKey` as **evidence** *alongside* it
  ([§9](#9-needsrepair-payload): a snapshot-scoped `topoKey` is evidence never
  identity, so it must not occupy the `elementId` slot). Previously the worker put the
  `topoKey` in the `elementId` slot (R-WP12 flag). The Rust parser now reads the
  `elementId` slot strictly (with a one-release tolerance: a legacy `topoKey`-only
  `autoBind` still parses, the `topoKey` landing as evidence). *Fixture bump:*
  `protocol/fixtures/resolve_refs.ndjson` (formerly under `worker/tests/fixtures/`) `r_autobind` now asserts the `elementId`
  slot present beside `topoKey`. No wire-shape change beyond code-to-spec (§7.5 already
  specified `elementId`); no canonical `protocol/fixtures/` change (they carry no
  `ResolveRefs` `autoBind` flow).

- **2026-07-19 — M4a: Extrude/Revolve profile carries `params.sketchId` +
  `params.regionId`; the worker selects the region by normative FNV id**
  (code-to-spec; **orchestrator-approved 2026-07-19**).
  [§7.3](#73-op-payload-schemas-vertical-slice), [§7.4](#74-sketch-solver-lane). The
  Rust wire layer lifts the core-only `profile` (`SketchRegionRef {sketchId,
  regionId, regionIdentityVersion?}`) to top-level `params.sketchId` +
  `params.regionId` + optional `params.regionIdentityVersion` (dropping the
  `profile` wrapper — §7.3 has no `profile`; Extrude AND Revolve), and the worker's
  `build_profile_face` selects the closed region whose normative FNV `regionId`
  ([§7.4](#74-sketch-solver-lane) `derive_region_id`, `r_<hash>`) matches. **Strict
  semantics:** a **non-empty** `regionId` MUST match a detected region — **no match is
  a deterministic `OP_FAILED`** (the `perStepResults` message names the requested id +
  the available ids; downstream is blocked, publish ≤ m−1), **never** a silent fallback
  to a different region (a stale id after a sketch edit must fail loudly, not extrude a
  wrong profile — the "never a silent wrong bind" principle). An **empty/absent**
  `regionId` keeps the V1 **first-region** fallback only when
  `regionIdentityVersion` is absent (single-region sketches; the region-selection
  micro-slice does not yet author a real id everywhere). Additive:
  `perStepResults[].message` on a failed step carries the §8 recoverable reason (a
  failed step emits no `planStep`, so this is its only channel to Rust; readers ignore
  unknown keys, §4). This closes the M2 `last_sketch_id` + first-region binding gap
  (multi-region / multi-sketch). *Fixture:* `worker/tests/fixtures/executeplan_region_nomatch.ndjson`
  (new) pins the no-match `OP_FAILED`. No canonical `protocol/fixtures/` change.

- **2026-07-19 — Rust wire layer conformance fix: params body-bearing fields now
  rendered in [§2](#2-identifier--scalar-types) `body_<uuid>` wire form**
  (code-to-spec; **no schema semantic change**). [§7.3](#73-op-payload-schemas-vertical-slice).
  The Rust wire translator now renders every body-bearing op-`params` field
  (`targetBodyId`, `toolBodyId`, `axis.bodyId`, and `targetFace(2).primary.bodyId`)
  in the worker's `body_<uuid>` id form on the way out, matching the `inputs[]`
  semantic-ref rendering that already did so. The `BodyId` core wire encoding was
  a bare uuid (the frozen document schema), which the worker's `body_<opId>`-keyed
  `BodyStore` could never resolve (standalone Boolean / Extrude-Cut/Add / ToFace all
  failed `REF_UNRESOLVED` / NeedsRepair). *This bullet aligns the code with the
  already-normative [§2](#2-identifier--scalar-types) `BodyId` wire form; the wire
  shape the worker parses is unchanged, so no `protocol/fixtures/` file changes (they
  already carry `body_<opId>`-form ids, never bare uuids). Orchestrator-approved
  2026-07-19.*

- **2026-07-18 — a from-0 plan is always base-valid; accept replaces the head
  wholesale** (D5, orchestrator-approved; R-WP11.2). [§7.2](#72-regen--executeplan).
  A **from-0 plan** — no `baseCheckpoint` AND `expectedBaseHash` == the empty-prefix
  anchor (`e3b0c442…`) — is now ALWAYS base-valid: the worker **skips the
  `expectedBaseHash` head-hash comparison**, builds the scratch from a **genuinely
  empty base**, and on `AcceptPrepared` **replaces the head wholesale** (bodies,
  partitions, `historyPrefixHash` = echoed last prefix token, adopted
  `documentRevision`, bumped `snapshotId`). `workerEpoch` fencing and all
  `AcceptPrepared`/`DiscardPrepared` fencing are unchanged; **incremental** plans
  (nonzero `expectedBaseHash`) keep the strict head-hash fence. *Reason:*
  `expectedBaseHash` pins the base a plan builds on, and a from-0 plan's base IS empty
  by definition, so its precondition is satisfiable regardless of the head. V1 is
  full-replay + wholesale-publish (the `RegenPlanner` always emits from-0 plans;
  checkpoints are UNSUPPORTED, [§7.7](#77-checkpoints)); once the head token advanced
  past the empty anchor at the first `AcceptPrepared`, the strict head-hash fence
  rejected every subsequent regen (the sequential-regen blocker before the M2 gate).
  No canonical `protocol/fixtures/` file embeds the old from-0 fencing rule (they
  carry no post-accept sequential-regen flow), so no canonical fixture bump is
  required; the worker's local `test_wp5_plan` + the Rust `worker_chaos` /
  `document_runtime` / `real_worker_smoke` tests cover the D5 sequence, and the
  `worker_chaos` F4 negative was retargeted from the empty anchor (now the from-0
  exemption) to a nonzero wrong hash.

- **2026-07-18 — `documentRevision` is a Rust-owned advisory stamp, not a fencing
  token; fencing = `expectedBaseHash` + `workerEpoch`** (D4, orchestrator-approved;
  R-WP11.1). [§2](#2-identifier--scalar-types), [§7.2](#72-regen--executeplan),
  [§8](#8-error-taxonomy). `ExecutePlan` and `AcceptPrepared` fencing drops the
  `documentRevision` equality check: a session-mutating request is fenced on
  `workerEpoch` (must match the head) **and** `expectedBaseHash` (must equal the head
  `historyPrefixHash`) only. `documentRevision` is a Rust-owned edit counter carried
  as an advisory stamp; the worker stores the plan's `documentRevision` in the
  prepared scratch and **adopts** it as its head `documentRevision` at
  `AcceptPrepared` (worker frame stamps thereafter echo it), instead of incrementing a
  worker-owned accept counter. *Reason:* the pre-D4 worker advanced `documentRevision`
  as its own accept counter, which diverged from Rust's edit counter; every post-edit
  regen (whose `documentRevision` runs ahead of the worker's last-accepted head) was
  then rejected with `PROTOCOL_ERROR`. Making `documentRevision` advisory + adopted
  fixes that while keeping the real precondition guards (`workerEpoch` +
  `expectedBaseHash`). No canonical `protocol/fixtures/` file embeds the old
  `documentRevision` fencing (they carry no `ExecutePlan` fencing flow), so no
  canonical fixture bump is required; the worker's local `executeplan_*` harness
  fixtures were updated to the D4 rule.

- **2026-07-17 — NeedsRepair evidence carries `scoringVersion`** (W-WP6,
  orchestrator sign-off pending). [§9](#9-needsrepair-payload) every NeedsRepair
  payload (in `planStep.needsRepair[]`, `ResolveRefs`, and the history-stage split
  ambiguity) now stamps `scoringVersion` = the `resolverVersion`
  ([§10](#10-resolution-ladder)) under which the candidate
  `score`/`margin`/`featureContributions` were computed. *Reason:* the normalized
  [0,1] scoring is versioned; a repair UI or a future Rust-side policy must know
  which scheme produced the numbers to compare or re-evaluate them. Additive +
  forward-compatible (readers ignore unknown keys per [§4](#4-json-encoding-rules));
  no shape change to existing fields.

- **2026-07-17 — NewBody `BodyId`s are worker-minted deterministic `body_<opId>`,
  adopted+fenced by Rust** (D1, orchestrator-approved; R-WP10). [§2](#2-identifier--scalar-types)
  and [§7.2](#72-regen--executeplan). A `bodyEvents` `created` id is now
  worker-minted `body_<opId>` (`<opId>` = the Rust-minted op record id, so the id is
  a pure function of the plan and replay is stable); Rust **adopts** it at
  `AcceptPrepared`, validating the `body_` prefix + a **known opId** + **uniqueness**,
  and **rejects** the prepared plan (`PROTOCOL_ERROR`, discard) on malformation or
  collision. A future split mints `body_<opId>:<k>` (deferred to W-WP6). *Reason:*
  split/merge body counts are unknowable before OCCT executes, so Rust could never
  pre-mint them; `opId` is Rust-owned, so determinism and replay stability hold with
  worker minting + Rust adoption. This refines the §2 `BodyId` "Rust-minted" note
  (loaded/imported bodies stay Rust-minted; only NewBody flips to worker-mint +
  adopt). No fixture embeds a contrary minting assumption (the current fixtures use
  `body_1` only as a loaded-body example), so no fixture bump is required.

- **2026-07-17 — Rust is the sole hash authority; `ExecutePlan` gains
  `prefixHashes`** (X-WP1, orchestrator-signed). [§7.2](#72-regen--executeplan)
  `ExecutePlan.args` adds `prefixHashes: [hex64, …]` (one opaque token per executed
  op, in `ops` order) alongside the existing `expectedBaseHash`. **Both are
  Rust-minted opaque tokens the worker stores/compares/echoes but NEVER computes.**
  Their provenance is now documented: the SHA-256 over the newline-joined
  *geometry-relevant canonical wire-op form* (`{opId, opType, stepIndex, inputs,
  params, determinism}`, sorted-key JSON), which **excludes** record-level cosmetics
  (`name`, record `extra`, `suppressed`) so a rename never invalidates a checkpoint
  while any geometry-affecting edit does. On `PlanPrepared` the worker echoes the
  token for its last executed op (or `expectedBaseHash` for a base-only prepare) as
  `historyPrefixHash`; Rust verifies the echo (mismatch ⇒ `PROTOCOL_ERROR`). *Reason:*
  the worker cannot see the Rust record shape, so an independently-computed hash
  would diverge; making the token opaque removes a class of false `PROTOCOL_ERROR`s
  and lets a rename/cosmetic edit reuse a checkpoint.

- **2026-07-17 — `elementMapDelta` entries require `bodyId`** (R-WP7.1 review F19,
  orchestrator-signed). [§7.2](#72-regen--executeplan) each `elementMapDelta.added`
  / `.relabeled` entry is now `{ elementId, topoKey, kind, bodyId }` — the owning
  body is **REQUIRED**, not inferred. *Reason:* a single step can create/modify
  several bodies; without an explicit `bodyId` the partition mapping had to guess
  (the "most-recently-created body" heuristic), which mis-partitioned elements when
  one step produced two bodies. The §7.2 example JSON was updated. `bodyId` is
  partition membership only — an element's identity (`elementId`) never changes
  because geometry changed (Invariant 1).

- **2026-07-17 — double-`ExecutePlan`-while-prepared rule** (W-WP4 → recorded here).
  [§7.2](#72-regen--executeplan) pins worker behaviour when an `ExecutePlan` arrives
  while a scratch job is already prepared: **same `jobId`** ⇒ idempotent retransmit,
  reply with the **cached `PlanPrepared`** (no re-execution); **different `jobId`** ⇒
  `PROTOCOL_ERROR` with `detail = { preparedJobId, requestedJobId }`, the held job
  left untouched. *Reason:* a worker holds at most one prepared job; the rule makes
  request retransmission safe and forbids clobbering an outstanding prepare.

- **2026-07-16 — Extrude ToFace targets are typed semantic refs** (R-WP2.1,
  orchestrator-signed). [§7.3](#73-op-payload-schemas-vertical-slice) Extrude
  replaces the bare-string `targetFaceId` / `targetFaceId2` with
  `targetFace` / `targetFace2` **semantic reference** objects (`{primary, intent,
  anchor}`, the shape already used by fillet edge refs). *Reason:* a bare id
  carries no anchor/intent, so a ToFace target could not be rebound by the
  resolution ladder after a parametric edit — it would be un-repairable,
  violating Invariants 2/3. The example JSON was updated accordingly. No other
  §7.3 op needed the same treatment: the Revolve `axis` is already a structured
  ref (`sketchLine`/`edge` with typed subfields), Boolean `targetBodyId`/
  `toolBodyId` reference whole **bodies** (referenced directly by id, not
  ladder-resolved sub-elements), and Fillet/Chamfer `edgeIds` stay bare strings
  because their per-edge repair evidence already rides in the op's `inputs[]`
  semantic refs (mirrored in the Rust core by `FilletParams.edges`).

- **2026-07-16 — Scalar/dimension fields accept number OR object** (R-WP2.1).
  [§7.3](#73-op-payload-schemas-vertical-slice) now states explicitly that a
  dimensional param may be a bare number or a `{value, expr?}` object and that
  both producers/readers must accept either; the Rust core normalizes to the
  object form on write. Documents the file↔wire form already in effect; no shape
  change to the examples (which keep the bare-number spelling).

- **2026-07-16 — `regionId` derivation made normative** (R-WP3 → recorded here).
  [§7.4](#74-sketch-solver-lane) SketchRegions now pins the exact FNV-1a-64
  algorithm (sorted 16-byte member UUIDs + winding byte, rendered `"r_%016x"`) so
  the C++ worker and Rust core produce identical region ids; reference impl is
  onecad-core `sketch/mod.rs::derive_region_id`.
