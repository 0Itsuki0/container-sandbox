//! Where the daemon and CLI keep their files.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// `~/Library/Application Support/container-sandbox`.
pub fn app_dir() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME is not set")?;
    Ok(Path::new(&home).join("Library/Application Support/container-sandbox"))
}

/// The daemon's Unix socket.
pub fn daemon_socket() -> Result<PathBuf> {
    Ok(app_dir()?.join("daemon.sock"))
}

/// Held by the running daemon, so only one runs.
pub fn daemon_lock() -> Result<PathBuf> {
    Ok(app_dir()?.join("daemon.lock"))
}

/// The daemon's stdout and stderr.
pub fn daemon_log() -> Result<PathBuf> {
    Ok(app_dir()?.join("daemon.log"))
}

/// Mounted into sandbox `id`'s container: the CA, the `xdg-open` helper, `start.sh`.
/// One per sandbox, so a sandbox can't read another's `start.sh` (its task).
pub fn sandbox_dir(id: &str) -> Result<PathBuf> {
    Ok(app_dir()?.join("sandboxes").join(id))
}

/// Every sandbox.
pub fn registry_file() -> Result<PathBuf> {
    Ok(app_dir()?.join("sandboxes.json"))
}
