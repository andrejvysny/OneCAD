//! Autosave layout + crash-recovery session markers.
//!
//! # Layout
//!
//! Under an app-data root, autosave state lives in an `autosave/` subdirectory:
//!
//! ```text
//! <app_data>/autosave/<documentId>.onecad         the autosave container
//! <app_data>/autosave/<documentId>.session.json   the live-session crash marker
//! ```
//!
//! While a document is open, the app writes a [`SessionMarker`] recording its
//! `pid`, the document's real on-disk path (if any), its title, and the last
//! autosave time. On a clean close the marker is removed ([`remove_marker`]). If the
//! app crashes, the marker survives.
//!
//! The next launch calls [`scan_recoverable`], which iterates the autosave
//! CONTAINERS and uses the marker only as evidence of who owns each one: a live
//! owner means skip, a dead owner means offer, and no marker at all still means
//! offer — as an unlabelled orphan. Keying discovery to the marker instead made a
//! container unreachable the moment its marker was consumed or lost, however recent
//! and however large the work in it. Recovery containers never expire by age.
//!
//! ## The autosave writer is the app's job
//!
//! This module owns only the **layout and marker lifecycle**. Writing the autosave
//! container reuses [`ContainerWriter`](super::container::ContainerWriter) at the
//! path from [`autosave_path`]; scheduling is the app layer's responsibility — there
//! are no timers here (the core stays pure and side-effect-explicit). It debounces,
//! bounded by [`AUTOSAVE_INTERVAL_SECS`], which `autosave::AUTOSAVE_MAX_AGE` reads.
//!
//! ## Platform note — liveness is injected
//!
//! [`scan_recoverable`] takes `pid_alive: impl Fn(u32) -> bool` rather than
//! probing processes itself, so `onecad-core` needs **no `libc`/`sysinfo`
//! dependency**. On Unix the app typically implements it as `kill(pid, 0) != ESRCH`;
//! on Windows via `OpenProcess`. A conservative predicate (treat unknown as alive)
//! simply defers recovery to a later launch — never a false "safe to discard".
//!
//! A pid can be reused, so a live pid proves only that SOME process has it. A host
//! that owns the profile exclusively decides from the marker itself instead, through
//! [`scan_unowned`].

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::ids::DocumentId;

use super::{IoError, IoResult};

/// The longest an autosave may be deferred once there is unsaved work, in seconds
/// The app scheduler debounces below this ceiling. Admission and IO add time;
/// this is not a guarantee that a checkpoint becomes durable within 60 seconds.
pub const AUTOSAVE_INTERVAL_SECS: u64 = 60;

/// The `.onecad` container extension (autosave files and real documents share it).
pub const CONTAINER_EXT: &str = "onecad";

/// The autosave directory under an app-data root (`<app_data>/autosave`).
#[must_use]
pub fn autosave_dir(app_data: &Path) -> PathBuf {
    app_data.join("autosave")
}

/// The autosave container path for a document
/// (`<app_data>/autosave/<documentId>.onecad`).
#[must_use]
pub fn autosave_path(app_data: &Path, document_id: DocumentId) -> PathBuf {
    autosave_dir(app_data).join(format!("{document_id}.{CONTAINER_EXT}"))
}

/// The session-marker path for a document
/// (`<app_data>/autosave/<documentId>.session.json`).
#[must_use]
pub fn marker_path(app_data: &Path, document_id: DocumentId) -> PathBuf {
    autosave_dir(app_data).join(format!("{document_id}.session.json"))
}

/// A live-session crash marker (V1/V2 plan "pid crash marker").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMarker {
    /// The document this session is editing.
    pub document_id: DocumentId,
    /// The owning process id (checked for liveness on the next launch).
    /// Zero releases ownership while preserving recovery metadata after dirty close.
    pub pid: u32,
    /// The document's real on-disk path, if it has been saved (RFC3339-free — a
    /// filesystem path). `None` for an unsaved (autosave-only) document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_path: Option<PathBuf>,
    /// Runtime and persisted generation that produced this recovery copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_session: Option<String>,
    /// Monotonic generation within the producing runtime session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persisted_generation: Option<u64>,
    /// RFC3339 timestamp of the last autosave (caller-supplied — the core does not
    /// read the wall clock).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_autosave: String,
    /// The document's display title at the last autosave.
    ///
    /// Recorded because the autosave container is named `<documentId>.onecad`, so
    /// re-opening it derives the title from that path and the recovered document
    /// comes up titled with a raw UUID. `opened_path` covers a saved document; this
    /// covers the never-saved one, which is exactly the case recovery matters most
    /// for. `None` on a marker written by a build older than this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// A recovery candidate produced by [`scan_recoverable`]: an autosave container no
/// live session owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryOffer {
    /// The document to offer for recovery.
    pub document_id: DocumentId,
    /// The autosave container to recover from.
    pub autosave_path: PathBuf,
    /// The session marker, when one survives — it carries the last-autosave time,
    /// the document's real path and its title, all of which the offer UI wants.
    ///
    /// `None` for an **orphan**: a container whose marker was lost, corrupted, or
    /// written by a build that crashed between the two writes. The container is
    /// still the user's work and is still offered; only the labelling degrades.
    pub marker: Option<SessionMarker>,
    /// The container's last-modified time in Unix-epoch milliseconds (`0` when
    /// unreadable). The offer ordering key — recency is what the user reasons
    /// about, and it is the one fact available with or without a marker.
    pub modified_ms: u64,
}

/// Writes (or overwrites) the session marker for the marker's document, durably
/// (tmp + `fsync` + rename + parent `fsync` — see [`super::durable_write`]).
/// Creates the autosave directory if absent.
///
/// # Errors
/// [`IoError::Io`] on a filesystem failure.
pub fn write_marker(app_data: &Path, marker: &SessionMarker) -> IoResult<()> {
    let path = marker_path(app_data, marker.document_id);
    let bytes = serde_json::to_vec_pretty(marker)
        .map_err(|e| IoError::Io(format!("marker serialize: {e}")))?;
    super::durable_write(&path, &bytes)
}

/// Removes a document's session marker (a clean close). Absent marker is not an
/// error.
///
/// # Errors
/// [`IoError::Io`] on a filesystem failure other than "not found".
pub fn remove_marker(app_data: &Path, document_id: DocumentId) -> IoResult<()> {
    let path = marker_path(app_data, document_id);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Releases a closed document's live ownership without losing recovery labels.
/// An absent or unreadable marker remains an orphan; the container is untouched.
pub fn release_marker(app_data: &Path, document_id: DocumentId) -> IoResult<()> {
    if let Some(mut marker) = read_marker(app_data, document_id) {
        marker.pid = 0;
        write_marker(app_data, &marker)?;
    }
    Ok(())
}

/// Scans the autosave directory for containers **no live session owns**, newest
/// first. Age alone never deletes recovery work.
///
/// ## Why this iterates containers, not markers
///
/// The container holds the work; the marker is only evidence about who owns it. An
/// earlier version iterated markers, which made every container reachable *solely*
/// through its marker — so consuming a marker (which `recover_document` did) or
/// losing one to a crash between the two writes silently orphaned the user's work
/// forever, however recent and however large. Inverting the loop means a lost
/// marker costs a label, not a document.
///
/// Per container:
///
/// * **marker present, owner alive** ⇒ skipped. A running session owns it, and
///   offering a document that is open in another window would be a lie.
/// * **marker present, owner dead** ⇒ offered, fully labelled.
/// * **marker present, pid zero** ⇒ offered after dirty close, fully labelled.
/// * **no marker** ⇒ offered as an orphan (`marker: None`), labelled by mtime only.
///
/// A missing autosave directory yields an empty list. Foreign files and unparseable
/// names are skipped. Unreadable markers degrade to orphan offers, never deletion.
///
/// `now` remains accepted for callers that inject their lifecycle clock.
///
/// # Errors
/// [`IoError::Io`] if the directory exists but cannot be read.
pub fn scan_recoverable(
    app_data: &Path,
    pid_alive: impl Fn(u32) -> bool,
    _now: SystemTime,
) -> IoResult<Vec<RecoveryOffer>> {
    scan_unowned(app_data, |_, marker| pid_alive(marker.pid))
}

/// [`scan_recoverable`] with ownership decided by the whole marker, for a host that
/// can prove more than a pid does. `owned` receives the container's document and its
/// marker; it is never asked about a released (`pid == 0`) or missing marker.
///
/// # Errors
/// [`IoError::Io`] if the directory exists but cannot be read.
pub fn scan_unowned(
    app_data: &Path,
    owned: impl Fn(DocumentId, &SessionMarker) -> bool,
) -> IoResult<Vec<RecoveryOffer>> {
    let dir = autosave_dir(app_data);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };

    let mut offers = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        // `<documentId>.onecad`, and nothing else in this directory.
        if path.extension().and_then(|e| e.to_str()) != Some(CONTAINER_EXT) {
            continue;
        }
        let Some(document_id) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<uuid::Uuid>().ok())
            .map(DocumentId)
        else {
            continue; // not one of ours.
        };

        let marker = read_marker(app_data, document_id);
        if marker
            .as_ref()
            .is_some_and(|m| m.pid != 0 && owned(document_id, m))
        {
            continue; // a live session owns this container.
        }

        let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        offers.push(RecoveryOffer {
            document_id,
            autosave_path: path,
            marker,
            modified_ms: modified.map(unix_millis).unwrap_or(0),
        });
    }
    // Newest first — recency is what the user reasons about when several sessions
    // crashed. `document_id` breaks ties so the order is total and reproducible
    // (directory iteration order is unspecified).
    offers.sort_by(|a, b| {
        b.modified_ms
            .cmp(&a.modified_ms)
            .then_with(|| a.document_id.as_uuid().cmp(&b.document_id.as_uuid()))
    });
    Ok(offers)
}

/// Reads a document's session marker, or `None` when it is absent, unreadable or
/// unparseable. All three mean the same thing to discovery: no owner evidence.
fn read_marker(app_data: &Path, document_id: DocumentId) -> Option<SessionMarker> {
    let bytes = std::fs::read(marker_path(app_data, document_id)).ok()?;
    serde_json::from_slice::<SessionMarker>(&bytes).ok()
}

/// A `SystemTime` as Unix-epoch milliseconds (`0` before the epoch).
fn unix_millis(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use uuid::Uuid;

    fn marker(app_data: &Path, id: DocumentId, pid: u32) -> SessionMarker {
        SessionMarker {
            document_id: id,
            pid,
            opened_path: Some(app_data.join("real.onecad")),
            runtime_session: None,
            persisted_generation: None,
            last_autosave: "2026-07-16T12:00:00Z".into(),
            title: Some("real".into()),
        }
    }

    /// A successful [`write_marker`] leaves the temp sibling cleaned up (consumed
    /// by the rename) and the marker's on-disk bytes exactly match what was
    /// authored — the durable-write shape (tmp + fsync + rename + parent fsync)
    /// must not perturb the content it carries.
    #[test]
    fn write_marker_is_durable_and_leaves_no_temp_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let id = DocumentId(Uuid::from_u128(0xFEED));
        let m = marker(root, id, 4242);

        write_marker(root, &m).unwrap();

        let path = marker_path(root, id);
        let temp = path.with_file_name(format!(
            "{}.tmp",
            path.file_name().unwrap().to_string_lossy()
        ));
        assert!(
            !temp.exists(),
            "the temp sibling must not survive a successful write"
        );

        let expected = serde_json::to_vec_pretty(&m).unwrap();
        let actual = std::fs::read(&path).unwrap();
        assert_eq!(
            actual, expected,
            "on-disk bytes match exactly what was authored"
        );
    }

    #[test]
    fn marker_lifecycle_write_read_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let id = DocumentId(Uuid::from_u128(0xABCD));
        write_marker(root, &marker(root, id, 4321)).unwrap();
        assert!(marker_path(root, id).exists());
        // idempotent overwrite
        write_marker(root, &marker(root, id, 4321)).unwrap();
        remove_marker(root, id).unwrap();
        assert!(!marker_path(root, id).exists());
        // remove of an absent marker is fine
        remove_marker(root, id).unwrap();
    }

    /// Writes a container, pausing first so its mtime is strictly newer than the
    /// previous one (the ordering key must be unambiguous).
    fn write_container_after_a_beat(root: &Path, id: DocumentId) {
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(autosave_path(root, id), b"x").unwrap();
    }

    #[test]
    fn scan_offers_only_containers_no_live_session_owns() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let dead = DocumentId(Uuid::from_u128(1));
        let alive = DocumentId(Uuid::from_u128(2));
        let dead_no_file = DocumentId(Uuid::from_u128(3));

        write_marker(root, &marker(root, dead, 1000)).unwrap();
        write_marker(root, &marker(root, alive, 2000)).unwrap();
        write_marker(root, &marker(root, dead_no_file, 3000)).unwrap();

        // The container is what is offered, so only `dead` and `alive` get one.
        std::fs::write(autosave_path(root, dead), b"x").unwrap();
        std::fs::write(autosave_path(root, alive), b"x").unwrap();

        let alive_pids = [2000u32];
        let offers =
            scan_recoverable(root, |pid| alive_pids.contains(&pid), SystemTime::now()).unwrap();
        assert_eq!(
            offers.len(),
            1,
            "the live session's container is not offered"
        );
        assert_eq!(offers[0].document_id, dead);
        assert_eq!(offers[0].marker.as_ref().unwrap().pid, 1000);
        // A marker with no container is not an offer — there is nothing to recover.
        assert!(!offers.iter().any(|o| o.document_id == dead_no_file));
    }

    #[test]
    fn scan_missing_dir_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let offers =
            scan_recoverable(&tmp.path().join("nope"), |_| false, SystemTime::now()).unwrap();
        assert!(offers.is_empty());
    }

    /// FIX PIN (was a characterization test of DI-1, data-integrity audit
    /// 2026-08-14). Discovery used to be keyed to the MARKER, so an autosave whose
    /// marker had been removed was unreachable no matter how recent or how large.
    /// That is exactly the state `api::recover_document` used to leave behind, and
    /// it meant a second crash after a Restore recovered nothing.
    ///
    /// Discovery now iterates CONTAINERS, so the work survives the loss of its
    /// marker. A green-to-red flip here means discovery went back to being
    /// marker-keyed.
    #[test]
    fn an_autosave_whose_marker_is_gone_is_still_offered() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let id = DocumentId(Uuid::from_u128(0xDEC0));

        write_marker(root, &marker(root, id, 1000)).unwrap();
        std::fs::write(autosave_path(root, id), b"recovered work").unwrap();
        // Control: with the marker present, a dead owner IS offered, fully labelled.
        let labelled = scan_recoverable(root, |_| false, SystemTime::now()).unwrap();
        assert_eq!(labelled.len(), 1);
        assert!(labelled[0].marker.is_some());

        remove_marker(root, id).unwrap();
        assert!(
            autosave_path(root, id).exists(),
            "precondition: the work is still on disk"
        );

        let orphaned = scan_recoverable(root, |_| false, SystemTime::now()).unwrap();
        assert_eq!(
            orphaned.len(),
            1,
            "the surviving container is still discoverable without its marker"
        );
        assert_eq!(orphaned[0].document_id, id);
        assert!(
            orphaned[0].marker.is_none(),
            "an orphan is offered, just unlabelled"
        );
    }

    #[test]
    fn scan_orders_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(autosave_dir(root)).unwrap();

        // Written oldest-first with ASCENDING uuids, so the expected answer
        // ([newest, middle, oldest]) is the exact reverse of a uuid-ordered scan —
        // which is what this replaced.
        let oldest = DocumentId(Uuid::from_u128(1));
        let middle = DocumentId(Uuid::from_u128(2));
        let newest = DocumentId(Uuid::from_u128(3));
        for id in [oldest, middle, newest] {
            write_container_after_a_beat(root, id);
        }

        let offers = scan_recoverable(root, |_| false, SystemTime::now()).unwrap();
        let order: Vec<DocumentId> = offers.iter().map(|o| o.document_id).collect();
        assert_eq!(order, vec![newest, middle, oldest]);
    }

    #[test]
    fn scan_preserves_old_dead_owner_and_markerless_containers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fresh = DocumentId(Uuid::from_u128(0xF1));
        let expired = DocumentId(Uuid::from_u128(0xE2));

        // Inject a clock beyond the former 30-day expiry without changing mtimes.
        let base = SystemTime::now();
        write_marker(root, &marker(root, expired, 1000)).unwrap();
        std::fs::write(autosave_path(root, expired), b"x").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        write_marker(root, &marker(root, fresh, 1000)).unwrap();
        std::fs::write(autosave_path(root, fresh), b"x").unwrap();
        let now = base + Duration::from_secs(31 * 24 * 60 * 60);

        let offers = scan_recoverable(root, |_| false, now).unwrap();
        assert_eq!(offers.len(), 2);
        assert_eq!(offers[0].document_id, fresh);
        assert!(
            autosave_path(root, expired).exists() && marker_path(root, expired).exists(),
            "age alone must not discard recovery work"
        );
        assert!(
            autosave_path(root, fresh).exists(),
            "a fresh one is untouched"
        );
        remove_marker(root, expired).unwrap();
        let offers = scan_recoverable(root, |_| false, now).unwrap();
        assert!(offers.iter().any(|offer| offer.document_id == expired));
    }

    /// Discovery must preserve a container dated in the
    /// FUTURE relative to the clock — a clock jump backwards, a restored backup, a
    /// copy off another machine — yields no age at all from `duration_since`, and
    /// reading that as "old" would delete live work.
    #[test]
    fn a_future_dated_container_is_never_swept() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let id = DocumentId(Uuid::from_u128(0xF117));
        std::fs::create_dir_all(autosave_dir(root)).unwrap();
        std::fs::write(autosave_path(root, id), b"x").unwrap();
        // A clock a year BEHIND the file puts its mtime in the future.
        let now = SystemTime::now() - Duration::from_secs(365 * 24 * 3600);

        let offers = scan_recoverable(root, |_| false, now).unwrap();
        assert_eq!(offers.len(), 1, "still offered");
        assert!(autosave_path(root, id).exists(), "and not deleted");
    }

    #[test]
    fn released_owner_retains_labels_without_probing_pid_zero() {
        let area = tempfile::tempdir().unwrap();
        let id = DocumentId(Uuid::from_u128(0xC105E));
        let original = marker(area.path(), id, std::process::id());
        write_marker(area.path(), &original).unwrap();
        std::fs::write(autosave_path(area.path(), id), b"unsaved work").unwrap();
        release_marker(area.path(), id).unwrap();
        let offers = scan_recoverable(
            area.path(),
            |pid| {
                assert_ne!(pid, 0, "zero means released, not a process group");
                true
            },
            SystemTime::now(),
        )
        .unwrap();
        assert_eq!(offers.len(), 1);
        let released = offers[0].marker.as_ref().unwrap();
        assert_eq!(released.pid, 0);
        assert_eq!(released.opened_path, original.opened_path);
        assert_eq!(released.title, original.title);
        assert_eq!(released.last_autosave, original.last_autosave);
    }

    #[test]
    fn corrupt_marker_keeps_container_recoverable() {
        let area = tempfile::tempdir().unwrap();
        let id = DocumentId(Uuid::from_u128(0xBAD));
        std::fs::create_dir_all(autosave_dir(area.path())).unwrap();
        std::fs::write(autosave_path(area.path(), id), b"unsaved work").unwrap();
        std::fs::write(marker_path(area.path(), id), b"corrupt").unwrap();
        release_marker(area.path(), id).unwrap();
        let offers = scan_recoverable(area.path(), |_| true, SystemTime::now()).unwrap();
        assert_eq!(offers.len(), 1);
        assert!(offers[0].marker.is_none());
        assert!(autosave_path(area.path(), id).exists());
    }

    #[test]
    fn scan_skips_foreign_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(autosave_dir(root)).unwrap();
        std::fs::write(autosave_dir(root).join("junk.session.json"), b"{not json").unwrap();
        std::fs::write(autosave_dir(root).join("readme.txt"), b"hi").unwrap();
        // Right extension, but the stem is not a document id.
        std::fs::write(autosave_dir(root).join("notauuid.onecad"), b"x").unwrap();
        let offers = scan_recoverable(root, |_| false, SystemTime::now()).unwrap();
        assert!(offers.is_empty());
    }

    /// An old marker (written before the `title` field existed) must still parse —
    /// `scan_recoverable` treats an unparseable marker as absent, so a strict field
    /// would silently downgrade every pre-upgrade offer to an unlabelled orphan.
    #[test]
    fn a_marker_without_a_title_still_parses() {
        let json = br#"{"documentId":"00000000-0000-0000-0000-0000000000ff","pid":7}"#;
        let parsed: SessionMarker = serde_json::from_slice(json).unwrap();
        assert_eq!(parsed.pid, 7);
        assert!(parsed.title.is_none());
        assert!(parsed.opened_path.is_none());
    }
}
