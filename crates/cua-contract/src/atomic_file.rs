//! Shared model-free locked atomic file replacement primitive.
//!
//! Uses `<path>.lock` advisory file locking, `create_new(true)` sibling
//! temporary file, `sync_all()`, and atomic `fs::rename`.
//! On any error, ONLY the temporary file is removed; the existing target file
//! is NEVER deleted before rename succeeds.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Return `<path>.<suffix>` in the same parent directory.
#[must_use]
pub fn sibling(path: &Path, suffix: impl AsRef<std::ffi::OsStr>) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

/// Acquire an exclusive OS file lock on `<path>.lock`.
///
/// The lock is held until the returned `File` is dropped.
pub fn lock_path(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(dir)?;
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(sibling(path, "lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// Write `bytes` to a brand-new sibling temporary file (`create_new(true)`),
/// `sync_all()`, and atomically rename over `path`.
///
/// Caller should hold [`lock_path`] across any read-modify-write cycle.
/// On failure, only the temporary file is removed; `path` remains untouched.
pub fn replace_unlocked(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(dir)?;
    }
    let temp = sibling(path, format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.write(true).create_new(true).open(&temp)?;
    let write_res = (|| {
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    fs::rename(&temp, path).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

/// Lock `<path>.lock`, read existing text (or `None` if absent), run `transform`,
/// and atomically replace `path` without ever deleting the existing target on error.
pub fn modify_text_locked<E, F>(path: &Path, transform: F) -> Result<(), E>
where
    E: From<io::Error>,
    F: FnOnce(Option<String>) -> Result<Option<String>, E>,
{
    let _guard = lock_path(path)?;
    let existing = match fs::read_to_string(path) {
        Ok(content) => Some(content),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    if let Some(updated) = transform(existing)? {
        replace_unlocked(path, updated.as_bytes())?;
    }
    Ok(())
}
