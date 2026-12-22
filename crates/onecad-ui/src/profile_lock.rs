//! The exclusive lock of one host's profile directory.
use std::{fs, path::Path};

/// Held by this process until dropped. A child process that is just being started shares
/// every descriptor until it executes its program, and closing ours would leave the lock
/// with that child: releasing it explicitly frees the profile at once. Without a drop (a
/// killed host) close-on-exec still keeps any running child from holding it.
#[derive(Debug)]
pub(crate) struct ProfileLock(fs::File);

impl ProfileLock {
    /// Locks the file at `path`, created if missing; `busy` is the error when another
    /// host holds it.
    pub(crate) fn acquire(path: &Path, busy: &str) -> Result<Self, String> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|error| error.to_string())?;
        file.try_lock().map_err(|_| busy.to_owned())?;
        Ok(Self(file))
    }

    /// What a starting child inherits: another descriptor of the same open file.
    #[cfg(test)]
    pub(crate) fn inherited(&self) -> fs::File {
        self.0.try_clone().unwrap()
    }
}

impl Drop for ProfileLock {
    fn drop(&mut self) {
        // On failure, closing the file is the release that remains.
        let _ = self.0.unlock();
    }
}
