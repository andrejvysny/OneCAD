//! Import-blob materialization: the bridge between the container's
//! content-addressed [`imports/`](onecad_core::io::imports) section and the
//! filesystem path the C++ worker actually reads.
//!
//! # Why a filesystem hop exists at all
//!
//! A `ImportStep` record's params are a **pointer** (`sourceSha256`), never a
//! payload — see [`ImportStepParams`]. The worker, on the other side of an OCW1
//! stdio pipe, needs *bytes*. Pushing megabytes of BinTools through the frame
//! layer on every regen would put the whole blob in every `ExecutePlan`; instead
//! Rust writes the blob ONCE to a temp file and lowers its path as the wire-only,
//! non-hashed `params.path` (SCHEMA §7.3 / §7.8 "Rust-provided temp paths").
//!
//! # Lifetime
//!
//! A materialized blob must outlive:
//!
//! * the **unlocked** `PreparedRegen::drive` window (the executor runs without the
//!   `DocumentRuntime` lock, so the runtime could be mutated meanwhile), and
//! * a **worker restart replay** (a crash re-executes the whole timeline from 0,
//!   which re-reads every import path).
//!
//! # Shared, reference-counted files
//!
//! Several documents can be open at once and may hold the same import digest. The
//! wire layer resolves a digest to ONE path, so per-document copies would let a
//! request built for document B embed document A's file, and closing A would
//! delete it before the worker read it. Instead every blob lives once per process
//! at `<tmp>/onecad-imports/shared-<pid>/<sha256>.<codec>` and the registry counts
//! how many [`ImportWorkspace`]s hold it. A workspace's drop releases only ITS
//! holds; the file goes away when the last holder lets go. A best-effort
//! [`sweep_stale_workspaces`] at startup removes what a crash left behind. No
//! daemon, no refcount file — just mtime and the pid in the directory name.
//!
//! # The path registry
//!
//! Lowering happens in [`wire`](crate::worker::wire), a pure function with no
//! access to the runtime, so the `sha → blob` mapping is process-global (the same
//! shape as that module's split-id interner). This is sound precisely BECAUSE the
//! key is a content address: every holder of a digest holds byte-identical bytes,
//! so the single shared file is correct for all of them.
//!
//! [`ImportStepParams`]: onecad_core::document::record::ImportStepParams

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use onecad_core::document::record::{ImportSourceCodec, ImportStepParams, IMPORT_HEAL_POLICY_V1};
use onecad_core::document::variables::Scalar;
use onecad_core::ids::DocumentId;
use onecad_core::io::imports::{ImportBlob, MAX_IMPORT_BLOB_BYTES};
use onecad_core::regen::{Diagnostic, Severity};

use crate::error::ApiError;
use crate::worker::{StepImport, StepInspection};

/// Hard cap on a source file this build will import, mirroring the container's
/// per-blob cap ([`MAX_IMPORT_BLOB_BYTES`], 256 MiB). Rejected BEFORE the bytes are
/// read, so a hostile file never costs more than a `metadata()` call.
pub const MAX_IMPORT_FILE_BYTES: u64 = MAX_IMPORT_BLOB_BYTES;

/// Above this the import still proceeds, but the returned diagnostics carry a
/// heads-up: the blob is held in memory by the runtime and re-written into the
/// container on every save.
pub const LARGE_IMPORT_HINT_BYTES: u64 = 64 * 1024 * 1024;

/// How long a leftover workspace directory survives before the startup sweep
/// removes it. Generous on purpose — the cost of keeping one is disk, the cost of
/// deleting a LIVE one is a broken regen.
pub const STALE_WORKSPACE_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The parent directory of every import workspace (the shared per-process
/// directory, and per-document directories left by older builds).
const WORKSPACE_ROOT: &str = "onecad-imports";

/// Name prefix of the per-process directory; the pid after it lets the sweep tell
/// a live process's files from a crashed one's.
const SHARED_PREFIX: &str = "shared-";

// ─────────────────────────────────────────────────────────────────────────────
// Process-wide `sha → shared blob` registry (read by wire lowering)
// ─────────────────────────────────────────────────────────────────────────────

/// One materialized file plus the number of workspaces keeping it alive.
#[derive(Debug)]
struct SharedBlob {
    path: PathBuf,
    holders: usize,
}

fn registry() -> &'static RwLock<HashMap<String, SharedBlob>> {
    static REGISTRY: OnceLock<RwLock<HashMap<String, SharedBlob>>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(HashMap::new()))
}

/// The one directory this process materializes blobs into.
fn shared_dir() -> PathBuf {
    std::env::temp_dir()
        .join(WORKSPACE_ROOT)
        .join(format!("{SHARED_PREFIX}{}", std::process::id()))
}

/// The filesystem path a materialized import blob is readable at, or `""` when the
/// digest has no live materialization.
///
/// The empty string is a deliberate, load-bearing answer: the wire layer lowers it
/// verbatim and the worker fails that ONE step with `OP_FAILED` (SCHEMA §7.3
/// "failure is recoverable"), which is the correct blast radius for a missing
/// source. See [`crate::worker::wire`]'s `inject_import_path`.
#[must_use]
pub fn resolve_blob_path(sha256: &str) -> String {
    let Ok(map) = registry().read() else {
        return String::new();
    };
    map.get(sha256)
        .filter(|blob| blob.path.is_file())
        .map(|blob| blob.path.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// ─────────────────────────────────────────────────────────────────────────────
// Per-document hold set
// ─────────────────────────────────────────────────────────────────────────────

/// One document runtime's claim on the shared blob files.
///
/// Files live in [`shared_dir`] (`<tmp>/onecad-imports/shared-<pid>/<sha256>.<codec>`);
/// the workspace only remembers WHICH digests it holds. Dropping it (document
/// close / swap) releases those holds, so a dropped workspace can neither delete a
/// file another open document still needs nor leave the wire layer pointing at a
/// deleted one.
#[derive(Debug)]
pub struct ImportWorkspace {
    dir: PathBuf,
    /// Digests this workspace has taken a hold on (at most one hold per digest).
    held: HashSet<String>,
}

impl ImportWorkspace {
    /// Transfers prepared source holds after the document transaction commits.
    pub(crate) fn adopt(&mut self, mut prepared: Self) {
        let shared: Vec<_> = prepared.held.intersection(&self.held).cloned().collect();
        for sha in shared {
            prepared.release(&sha);
        }
        self.held.extend(prepared.held.drain());
    }

    /// A workspace for `document`. The directory is created lazily on the first
    /// [`materialize`](Self::materialize), so a document with no imports (the
    /// overwhelming majority) touches the filesystem zero times.
    ///
    /// The id is unused: blobs are keyed by content, not by owner. The parameter
    /// stays so callers keep one constructor shape.
    #[must_use]
    pub fn new(_document: DocumentId) -> Self {
        Self {
            dir: shared_dir(),
            held: HashSet::new(),
        }
    }

    pub(crate) fn release(&mut self, sha: &str) {
        if !self.held.remove(sha) {
            return;
        }
        let Ok(mut map) = registry().write() else {
            return;
        };
        let Some(blob) = map.get_mut(sha) else {
            return;
        };
        blob.holders = blob.holders.saturating_sub(1);
        if blob.holders == 0 {
            if let Some(blob) = map.remove(sha) {
                let _ = std::fs::remove_file(blob.path);
            }
        }
    }

    /// The shared directory blobs are materialized into (may not exist until the
    /// first materialization). It is per process, not per document.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Ensures `<shared dir>/<sha256>.<codec>` holds `bytes` and that this
    /// workspace holds a reference to it. Re-materializing an already-held digest
    /// takes no new hold.
    ///
    /// # Errors
    /// [`std::io::Error`] on a filesystem failure. The caller treats this as
    /// non-fatal for OPEN (the record then fails loudly at its own step) and as
    /// fatal for IMPORT (authoring a record whose source cannot be written would
    /// persist a document that never regenerates).
    pub fn materialize(
        &mut self,
        sha256: &str,
        codec: ImportSourceCodec,
        bytes: &[u8],
    ) -> std::io::Result<PathBuf> {
        let path = self.dir.join(format!("{sha256}.{}", codec.extension()));
        let already_held = self.held.contains(sha256);
        if already_held && path.is_file() {
            return Ok(path);
        }
        // The lock spans the existence check AND the write: otherwise a concurrent
        // last-holder drop could delete the file between our check and our hold.
        let mut map = registry()
            .write()
            .map_err(|_| std::io::Error::other("import registry poisoned"))?;
        let live = map.get(sha256).filter(|blob| blob.path.is_file());
        let (path, previous) = match live {
            Some(blob) => (blob.path.clone(), blob.holders),
            None => {
                std::fs::create_dir_all(&self.dir)?;
                // Content-addressed, so a leftover with this name holds these exact
                // bytes; rewriting is harmless and covers a truncated leftover.
                std::fs::write(&path, bytes)?;
                let previous = map.get(sha256).map_or(0, |blob| blob.holders);
                (path, previous)
            }
        };
        // A re-write for an already-held digest (file purged behind our back)
        // must not count this workspace twice, or drop would leak the entry.
        let holders = previous + usize::from(!already_held);
        map.insert(
            sha256.to_string(),
            SharedBlob {
                path: path.clone(),
                holders,
            },
        );
        self.held.insert(sha256.to_string());
        tracing::debug!(sha = %sha256, path = %path.display(), bytes = bytes.len(), holders, "import blob materialized");
        Ok(path)
    }
}

impl Drop for ImportWorkspace {
    fn drop(&mut self) {
        if self.held.is_empty() {
            return;
        }
        let Ok(mut map) = registry().write() else {
            return;
        };
        // Deleting under the lock keeps release atomic with a concurrent
        // `materialize` that would otherwise revive an entry we are removing.
        for sha in &self.held {
            let Some(blob) = map.get_mut(sha) else {
                continue;
            };
            blob.holders = blob.holders.saturating_sub(1);
            if blob.holders > 0 {
                continue;
            }
            if let Some(blob) = map.remove(sha) {
                if let Err(e) = std::fs::remove_file(&blob.path) {
                    tracing::debug!(path = %blob.path.display(), error = %e, "import blob cleanup failed");
                }
            }
        }
        // Best-effort: only succeeds once the directory is empty.
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// The owning pid encoded in a workspace directory name: `shared-<pid>` for the
/// per-process directory, or `<documentId>-<pid>-<seq>` for the per-document ones
/// older builds left behind. A document id may itself contain '-', so there the
/// pid is the second-to-last '-' separated component.
fn parse_workspace_pid(name: &str) -> Option<u32> {
    if let Some(pid) = name.strip_prefix(SHARED_PREFIX) {
        return pid.parse::<u32>().ok();
    }
    let mut parts = name.rsplit('-');
    let _seq = parts.next()?;
    let pid_str = parts.next()?;
    pid_str.parse::<u32>().ok()
}

/// Removes `onecad-imports/*` directories older than `max_age` — workspaces a crash
/// (or a kill -9) left behind, since [`ImportWorkspace::drop`] never ran.
///
/// Directories whose embedded process id is still alive are preserved, even if old,
/// so a second running instance never deletes another live instance's workspace
/// (including its `shared-<pid>` blob directory).
///
/// Best-effort and cheap: one directory listing plus an mtime stat each, no
/// recursion into live directories, every failure ignored. Safe to call at every
/// startup. Returns the number of directories removed (tests / diagnostics).
pub fn sweep_stale_workspaces(max_age: Duration) -> usize {
    let root = std::env::temp_dir().join(WORKSPACE_ROOT);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return 0; // never created — nothing to sweep
    };
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_dir() {
            continue;
        }
        let stale = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > max_age);
        if !stale {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if parse_workspace_pid(&name_str).is_some_and(crate::autosave::pid_alive) {
            tracing::debug!(dir = %entry.path().display(), "skipping live import workspace");
            continue;
        }
        if std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::info!(removed, root = %root.display(), "swept stale import workspaces");
    }
    removed
}

// ─────────────────────────────────────────────────────────────────────────────
// The import preflight (read → probe → params)
// ─────────────────────────────────────────────────────────────────────────────

/// Everything an `ImportStep` record needs, produced WITHOUT touching the document:
/// the params to author plus the two blobs to persist. Built by [`prepare_import`].
///
/// **Converted-primary replay policy** (W0 decision, codec chosen by the worker):
/// `params.source_sha256` addresses the healed kernel blob so replay never
/// re-parses STEP, while the user's original file is co-stored under
/// `params.provenance_sha256` for re-export / re-heal / audit. `blobs` carries
/// both, and `referenced_import_shas` pins both at save.
#[derive(Debug, Clone)]
pub struct PreparedImport {
    /// The record params (already `validate`d).
    pub params: ImportStepParams,
    /// `(sha256, blob)` for the converted replay blob AND the provenance STEP, in
    /// that order.
    pub blobs: Vec<(String, ImportBlob)>,
    /// How many bodies this import will mint (SCHEMA §7.3 ordinal children).
    pub solid_count: usize,
    /// STEP product names in ordinal order, for body naming (best effort).
    pub product_names: Vec<String>,
    /// Advisory findings of the read (`(code, message)`), such as skipped surface
    /// geometry. `add_import_record` puts them on the record's feature row.
    pub diagnostics: Vec<(String, String)>,
}

impl PreparedImport {
    /// The findings as the feature diagnostics the host shows. The probe succeeded,
    /// so each is a warning, as on the wire (SCHEMA §7.8 `InspectStep`).
    #[must_use]
    pub fn feature_diagnostics(&self) -> Vec<Diagnostic> {
        self.diagnostics
            .iter()
            .map(|(code, message)| Diagnostic {
                severity: Severity::Warning,
                code: code.clone(),
                message: message.clone(),
                stage: Some("import".into()),
                reason_code: None,
                evidence: None,
            })
            .collect()
    }
}

/// Reads `path`, probes it through the worker, and builds the record + blobs.
///
/// The document is NOT touched: on any failure the caller authors no record and
/// reports the error, so a bad STEP file leaves the open document exactly as it
/// was. The worker round-trip means the caller must NOT hold the `DocumentRuntime`
/// lock across this call.
///
/// # Errors
/// * [`ApiError::Io`] — unreadable file, or one over [`MAX_IMPORT_FILE_BYTES`].
/// * [`ApiError::OpFailed`] — the worker could not read the file, or recovered no
///   solid from it.
/// * [`ApiError::Worker`] — a protocol/transport failure.
pub async fn prepare_import(
    importer: &dyn StepImport,
    path: &Path,
) -> Result<PreparedImport, ApiError> {
    let meta = std::fs::metadata(path)
        .map_err(|e| ApiError::Io(format!("cannot read {}: {e}", path.display())))?;
    if meta.len() > MAX_IMPORT_FILE_BYTES {
        return Err(ApiError::Io(format!(
            "{} is {:.1} MiB — over the {} MiB import limit",
            path.display(),
            meta.len() as f64 / (1024.0 * 1024.0),
            MAX_IMPORT_FILE_BYTES / (1024 * 1024),
        )));
    }
    let source_bytes = std::fs::read(path)
        .map_err(|e| ApiError::Io(format!("cannot read {}: {e}", path.display())))?;
    let source_sha = sha256_hex(&source_bytes);

    // The probe IS the conversion lane: one read of the user's file yields both the
    // metadata and the canonical replay bytes the record will use (SCHEMA §7.8).
    let inspection: StepInspection = importer.inspect_step(path, true).await?;
    if inspection.solid_count == 0 {
        return Err(ApiError::OpFailed {
            message: format!(
                "no solid recovered from {} — nothing to import",
                path.display()
            ),
            diagnostics: Vec::new(),
        });
    }
    // The WORKER names its preferred replay codec; Rust does not hardcode one. An
    // unknown value is a hard stop rather than a fallback: authoring a record under
    // the wrong codec would persist a document whose replay reads the bytes with the
    // wrong reader.
    let codec = ImportSourceCodec::from_extension(&inspection.geometry_codec).ok_or_else(|| {
        ApiError::Worker(format!(
            "InspectStep reported geometryCodec `{}`, which this build cannot store",
            inspection.geometry_codec
        ))
    })?;
    if !codec.is_converted() {
        return Err(ApiError::Worker(format!(
            "InspectStep reported geometryCodec `{}` for the conversion lane — expected a \
             converted replay form",
            inspection.geometry_codec
        )));
    }
    let geometry_bytes = inspection.geometry_bytes.clone().ok_or_else(|| {
        ApiError::Worker("InspectStep returned no geometry bytes for the conversion lane".into())
    })?;
    if geometry_bytes.len() as u64 > MAX_IMPORT_BLOB_BYTES {
        return Err(ApiError::Io(format!(
            "converted geometry is {:.1} MiB — over the {} MiB import limit",
            geometry_bytes.len() as f64 / (1024.0 * 1024.0),
            MAX_IMPORT_BLOB_BYTES / (1024 * 1024),
        )));
    }
    let geometry_sha = sha256_hex(&geometry_bytes);

    let mut diagnostics = inspection.diagnostics.clone();
    if meta.len() > LARGE_IMPORT_HINT_BYTES {
        diagnostics.push((
            "STEP_LARGE_SOURCE".into(),
            format!(
                "{:.0} MiB source: it is stored in the document and kept in memory while the \
                 document is open",
                meta.len() as f64 / (1024.0 * 1024.0)
            ),
        ));
    }

    let source_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "import.step".to_string());

    // Degenerate but possible: a STEP whose converted blob hashes to the same digest
    // as the source file. `provenanceSha256` MUST differ from `sourceSha256` (core
    // validation), and it would address the same blob anyway, so drop it.
    let provenance = (geometry_sha != source_sha).then(|| source_sha.clone());

    let params = ImportStepParams {
        source_sha256: geometry_sha.clone(),
        source_codec: codec,
        source_name,
        heal_policy: IMPORT_HEAL_POLICY_V1.to_string(),
        unit_scale: Scalar::new(1.0),
        brep_format: Some(inspection.geometry_format),
        provenance_sha256: provenance,
        extra: Default::default(),
    };
    params.validate().map_err(ApiError::InvalidCommand)?;

    let mut blobs = vec![(
        geometry_sha,
        ImportBlob {
            codec,
            bytes: Arc::new(onecad_core::io::imports::OwnedSource::untracked(
                geometry_bytes,
            )),
        },
    )];
    if params.provenance_sha256.is_some() {
        blobs.push((
            source_sha,
            ImportBlob {
                codec: ImportSourceCodec::Step,
                bytes: Arc::new(onecad_core::io::imports::OwnedSource::untracked(
                    source_bytes,
                )),
            },
        ));
    }

    tracing::info!(
        source = %params.source_name,
        solids = inspection.solid_count,
        unit = %inspection.source_unit,
        codec = %inspection.geometry_codec,
        geometry_format = inspection.geometry_format,
        sha = %params.source_sha256,
        "importStep: prepared"
    );

    Ok(PreparedImport {
        params,
        blobs,
        solid_count: inspection.solid_count,
        product_names: inspection.product_names,
        diagnostics,
    })
}

/// Lowercase-hex SHA-256 of `bytes` — the container's import-blob key form.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().fold(String::with_capacity(64), |mut s, b| {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_is_the_container_key_form() {
        // Anchor: SHA-256 of the empty input, lowercase, 64 chars.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn workspace_materializes_registers_and_cleans_up() {
        let doc = DocumentId::new();
        let sha = sha256_hex(b"solid bytes");
        let path = {
            let mut ws = ImportWorkspace::new(doc);
            let path = ws
                .materialize(&sha, ImportSourceCodec::Brep, b"solid bytes")
                .expect("materialize");
            assert!(path.is_file(), "the blob must be readable by the worker");
            assert_eq!(
                resolve_blob_path(&sha),
                path.to_string_lossy(),
                "lowering must resolve the materialized path"
            );
            // Idempotent: the same digest twice is one file, one registration.
            let again = ws
                .materialize(&sha, ImportSourceCodec::Brep, b"solid bytes")
                .expect("re-materialize");
            assert_eq!(again, path);
            path
        };
        assert!(!path.exists(), "drop must remove the workspace directory");
        assert_eq!(
            resolve_blob_path(&sha),
            "",
            "drop must unregister the path so lowering reports MISSING, not a dead path"
        );
    }

    #[test]
    fn two_workspaces_over_one_digest_survive_each_others_teardown() {
        let sha = sha256_hex(b"shared bytes");
        let mut keeper = ImportWorkspace::new(DocumentId::new());
        let kept = keeper
            .materialize(&sha, ImportSourceCodec::Brep, b"shared bytes")
            .expect("materialize keeper");
        {
            let mut doomed = ImportWorkspace::new(DocumentId::new());
            let other = doomed
                .materialize(&sha, ImportSourceCodec::Brep, b"shared bytes")
                .expect("materialize doomed");
            assert_eq!(other, kept, "both runtimes share ONE refcounted file");
        }
        assert_eq!(
            resolve_blob_path(&sha),
            kept.to_string_lossy(),
            "a dropped workspace must not invalidate a live one's materialization"
        );
    }

    /// A [`StepImport`] that fails the test if it is ever called — the size cap must
    /// reject BEFORE any worker round-trip (and before the bytes are read).
    struct NeverProbed;

    #[async_trait::async_trait]
    impl StepImport for NeverProbed {
        async fn inspect_step(
            &self,
            _path: &Path,
            _include_geometry: bool,
        ) -> Result<StepInspection, onecad_core::regen::EngineError> {
            panic!("an over-cap file must be rejected before the worker is asked to read it");
        }
    }

    #[tokio::test]
    async fn an_over_cap_source_is_rejected_by_size_alone() {
        let dir = std::env::temp_dir().join(format!("onecad-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("huge.step");
        // Sparse: `set_len` past the cap costs no disk and no read.
        let file = std::fs::File::create(&path).expect("create");
        file.set_len(MAX_IMPORT_FILE_BYTES + 1).expect("set_len");
        drop(file);

        let err = prepare_import(&NeverProbed, &path)
            .await
            .expect_err("over-cap must be rejected");
        let message = err.to_string();
        assert!(
            matches!(err, ApiError::Io(_)) && message.contains("256"),
            "the rejection must NAME the cap so the user knows the limit, got {message:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_leaves_fresh_workspaces_alone() {
        let mut ws = ImportWorkspace::new(DocumentId::new());
        let sha = sha256_hex(b"fresh");
        let path = ws
            .materialize(&sha, ImportSourceCodec::Step, b"fresh")
            .expect("materialize");
        sweep_stale_workspaces(STALE_WORKSPACE_AGE);
        assert!(path.is_file(), "a just-created workspace is never stale");
    }

    #[test]
    fn materialize_rewrites_file_deleted_behind_its_back() {
        let mut ws = ImportWorkspace::new(DocumentId::new());
        let sha = sha256_hex(b"will-be-purged");
        let path = ws
            .materialize(&sha, ImportSourceCodec::Brep, b"solid bytes")
            .expect("materialize");
        assert!(path.is_file());

        // Simulate a temp-directory purge or a cross-instance sweep that removes
        // the file while this workspace still owns the digest.
        std::fs::remove_file(&path).expect("remove simulated purge");
        assert!(!path.is_file());

        let again = ws
            .materialize(&sha, ImportSourceCodec::Brep, b"solid bytes")
            .expect("re-materialize must restore the file");
        assert_eq!(again, path);
        assert!(
            path.is_file(),
            "re-materialize must recreate a missing file"
        );
        assert_eq!(
            resolve_blob_path(&sha),
            path.to_string_lossy(),
            "lowering must resolve the restored path"
        );
    }

    #[test]
    fn sweep_skips_live_pids_and_removes_dead_ones() {
        let root = std::env::temp_dir().join(WORKSPACE_ROOT);
        std::fs::create_dir_all(&root).expect("workspace root");

        // A directory bound to the current process must survive.
        let live_dir = root.join(format!("doc-live-{}-0", std::process::id()));
        std::fs::create_dir_all(&live_dir).expect("live dir");

        // A directory bound to a process that has already exited must be swept.
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn child");
        let dead_pid = child.id();
        let _ = child.wait();
        let dead_dir = root.join(format!("doc-dead-{dead_pid}-0"));
        std::fs::create_dir_all(&dead_dir).expect("dead dir");

        // Age the directories by a tiny amount so zero max_age treats them as stale.
        std::thread::sleep(Duration::from_millis(10));
        sweep_stale_workspaces(Duration::ZERO);

        assert!(live_dir.exists(), "live-pid workspace must not be swept");
        assert!(!dead_dir.exists(), "dead-pid workspace must be swept");

        let _ = std::fs::remove_dir_all(&live_dir);
    }

    /// A [`StepImport`] that returns geometry bytes larger than the per-blob cap.
    struct OverCapGeometry;

    #[async_trait::async_trait]
    impl StepImport for OverCapGeometry {
        async fn inspect_step(
            &self,
            _path: &Path,
            _include_geometry: bool,
        ) -> Result<StepInspection, onecad_core::regen::EngineError> {
            Ok(StepInspection {
                solid_count: 1,
                source_unit: "MM".into(),
                bbox: ([0.0, 0.0, 0.0], [1.0, 1.0, 1.0]),
                product_names: vec!["thing".into()],
                geometry_codec: "xbf".into(),
                geometry_format: 4,
                diagnostics: Vec::new(),
                geometry_bytes: Some(vec![0u8; (MAX_IMPORT_BLOB_BYTES + 1) as usize]),
            })
        }
    }

    #[tokio::test]
    async fn an_over_cap_converted_geometry_is_rejected() {
        let dir = std::env::temp_dir().join(format!("onecad-cap-converted-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("huge.step");
        std::fs::write(&path, b"x").expect("create");

        let err = prepare_import(&OverCapGeometry, &path)
            .await
            .expect_err("over-cap converted geometry must be rejected");
        let message = err.to_string();
        assert!(
            matches!(err, ApiError::Io(_)) && message.contains("256"),
            "the rejection must NAME the cap so the user knows the limit, got {message:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
#[path = "imports_tests.rs"]
mod shared_tests;
