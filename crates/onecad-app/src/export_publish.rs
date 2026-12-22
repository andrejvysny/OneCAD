//! All-or-nothing publication of an exported file (ONECAD-391A).
//!
//! The exporter — the worker or Rust — writes to an exclusively created file next
//! to the target. Only a complete, synced file is renamed over the target, so any
//! failure or abandoned caller leaves the previous file as it was.
//!
//! Destination rules, the same for every format:
//! - a symlink is written through: the link stays, the file it names is replaced;
//! - an existing file keeps its permission bits; a new one gets the umask default;
//! - a file the user cannot write is refused, although a rename could replace it;
//! - anything else that exists (directory, device, pipe) is refused.
//!
//! Replacement needs a writable directory. Other hard links keep the old content.

use std::{
    fs::{File, OpenOptions},
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use crate::error::ApiError;

/// The kernel's own limit on symlinks in one lookup (Linux; macOS allows 32).
const MAX_LINKS: usize = 40;

/// A staged file, removed on drop unless it was published.
pub(crate) struct StagedExport {
    staged: tempfile::TempPath,
    destination: PathBuf,
}

impl StagedExport {
    /// Creates the empty staged file in the destination's directory.
    pub(crate) fn create(target: &Path) -> Result<Self, ApiError> {
        Self::create_inner(target).map_err(|error| failed("prepare", target, &error))
    }

    fn create_inner(target: &Path) -> io::Result<Self> {
        let destination = resolve_links(target)?;
        if destination.file_name().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the destination needs a file name",
            ));
        }
        let existing = existing_permissions(&destination)?;
        // The extension stays: an exporter may derive the format from it.
        let suffix = destination
            .extension()
            .map(|extension| format!(".{}", extension.to_string_lossy()))
            .unwrap_or_default();
        let mut builder = tempfile::Builder::new();
        builder.prefix(".onecad-export-").suffix(&suffix);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The open call applies the umask, unlike tempfile's private 0600.
            builder.permissions(std::fs::Permissions::from_mode(0o666));
        }
        let staged = builder.tempfile_in(parent(&destination))?.into_temp_path();
        if let Some(permissions) = existing {
            std::fs::set_permissions(&staged, permissions)?;
        }
        Ok(Self {
            staged,
            destination,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.staged
    }

    /// Flushes the finished file. The exporter may have been another process, so
    /// this reopens the path instead of trusting a handle held since creation.
    pub(crate) fn sync(&self) -> Result<(), ApiError> {
        let file = File::open(&self.staged);
        file.and_then(|file| file.sync_all())
            .map_err(|error| failed("finish", &self.destination, &error))
    }

    /// Renames the synced file over the destination.
    pub(crate) fn publish(self) -> Result<(), ApiError> {
        #[cfg(test)]
        test_hook::check(&self.destination)?;
        let Self {
            staged,
            destination,
        } = self;
        staged
            .persist(&destination)
            .map_err(|error| failed("replace", &destination, &error.error))?;
        #[cfg(unix)]
        File::open(parent(&destination))
            .and_then(|directory| directory.sync_all())
            .map_err(|error| {
                ApiError::Io(format!(
                    "{} was exported, but directory durability could not be confirmed: {error}",
                    destination.display()
                ))
            })?;
        Ok(())
    }
}

/// Runs `write` against a staged path and publishes the file it completes.
///
/// The work runs in its own task. A caller that goes away mid-export therefore
/// does not remove the staged file while a worker process still writes to it (the
/// worker would create it again): the task outlives the caller, sees that it was
/// abandoned and discards the finished file.
pub(crate) async fn export_atomically<W, F>(target: &str, write: W) -> Result<(), ApiError>
where
    W: FnOnce(String) -> F + Send + 'static,
    F: Future<Output = Result<(), ApiError>> + Send,
{
    let target = PathBuf::from(target);
    let abandoned = Arc::new(AtomicBool::new(false));
    let caller = AbandonOnDrop(abandoned.clone());
    let task = tokio::spawn(async move {
        let staged = blocking(move || StagedExport::create(&target)).await?;
        let path = staged.path().to_str().map(str::to_owned).ok_or_else(|| {
            ApiError::Io("export: the destination path is not valid UTF-8".into())
        })?;
        write(path).await?;
        blocking(move || {
            staged.sync()?;
            if abandoned.load(Ordering::Acquire) {
                return Err(ApiError::Cancelled("export abandoned".into()));
            }
            staged.publish()
        })
        .await
    });
    let result = joined(task.await);
    drop(caller);
    result
}

struct AbandonOnDrop(Arc<AtomicBool>);
impl Drop for AbandonOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Runs filesystem work off the async threads.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    joined(tokio::task::spawn_blocking(work).await)
}

fn joined<T>(result: Result<Result<T, ApiError>, tokio::task::JoinError>) -> Result<T, ApiError> {
    result.unwrap_or_else(|error| Err(ApiError::Io(format!("export did not complete: {error}"))))
}

fn failed(action: &str, target: &Path, error: &io::Error) -> ApiError {
    ApiError::Io(format!("export: {action} {}: {error}", target.display()))
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// The file a symlinked target names, whether or not that file exists yet.
fn resolve_links(target: &Path) -> io::Result<PathBuf> {
    let mut path = target.to_path_buf();
    for _ in 0..MAX_LINKS {
        match path.symlink_metadata() {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                path = parent(&path).join(std::fs::read_link(&path)?);
            }
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(path),
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("too many levels of symbolic links"))
}

/// Permission bits to carry over from a replaceable file; `None` when it is new.
fn existing_permissions(destination: &Path) -> io::Result<Option<std::fs::Permissions>> {
    let metadata = match destination.metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Err(io::Error::other("the destination is not a regular file"));
    }
    // Opened without truncation: only asks whether the user may write it.
    OpenOptions::new().write(true).open(destination)?;
    let permissions = metadata.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Never set-uid, set-gid or sticky on a file this process now owns.
        Ok(Some(std::fs::Permissions::from_mode(
            permissions.mode() & 0o777,
        )))
    }
    #[cfg(not(unix))]
    Ok(Some(permissions))
}

/// Fails one destination's publish, after its staged file is complete.
#[cfg(test)]
pub(crate) mod test_hook {
    use super::*;
    use std::sync::Mutex;

    static FAIL: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(crate) fn fail_next(destination: &Path) {
        FAIL.lock().unwrap().push(destination.to_path_buf());
    }

    pub(super) fn check(destination: &Path) -> Result<(), ApiError> {
        let mut armed = FAIL.lock().unwrap();
        let Some(index) = armed.iter().position(|path| path == destination) else {
            return Ok(());
        };
        armed.remove(index);
        Err(ApiError::Io("injected publish failure".into()))
    }
}
