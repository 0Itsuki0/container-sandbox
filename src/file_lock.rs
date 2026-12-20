//! Exclusive file locks: across processes, and across threads of one.

use std::fs::{File, OpenOptions};
use std::path::Path;

use anyhow::Result;

/// Wait for, then take, an exclusive lock on `path` (created if missing). Released when the file
/// is dropped.
pub(crate) fn lock_file(path: &Path) -> Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    file.lock()?;
    Ok(file)
}
