//! Where the daemon and CLI keep their files.

use std::path::PathBuf;

use anyhow::{Context, Result};

/// `~/Library/Application Support/container-sandbox`.
pub(crate) fn app_dir() -> Result<PathBuf> {
    let home = std::env::home_dir().context("could not determine the home directory")?;
    Ok(home.join("Library/Application Support/container-sandbox"))
}

/// The daemon's Unix socket.
pub(crate) fn daemon_socket() -> Result<PathBuf> {
    Ok(app_dir()?.join("daemon.sock"))
}

/// The daemon's stdout and stderr.
pub(crate) fn daemon_log() -> Result<PathBuf> {
    Ok(app_dir()?.join("daemon.log"))
}

/// Mounted into sandbox `id`'s container: the CA, the `xdg-open` helper, `start.sh`.
/// One per sandbox, so a sandbox can't read another's `start.sh` (its task).
pub(crate) fn sandbox_dir(id: &str) -> Result<PathBuf> {
    Ok(app_dir()?.join("sandboxes").join(id))
}

/// Sandbox `id`'s mirror of the host's read-only settings; mounted read-only into its container.
/// Outside `sandbox_dir`, so it's mounted on its own.
pub(crate) fn read_only_mirror_dir(id: &str) -> Result<PathBuf> {
    Ok(app_dir()?.join("read-only-mirror").join(id))
}

/// Sandbox `id`'s mount sources for its read-write settings: symlinks to the host folders. The
/// container mounts them, resolving their targets at every start, so they can follow the config home.
pub(crate) fn mount_sources_dir(id: &str) -> Result<PathBuf> {
    Ok(app_dir()?.join("mount-sources").join(id))
}

/// Every sandbox.
pub(crate) fn registry_file() -> Result<PathBuf> {
    Ok(app_dir()?.join("sandboxes.json"))
}

/// Sandbox `name`'s own settings: `<agent>/`, its agent's config folder.
pub(crate) fn sandbox_settings_dir(name: &str) -> Result<PathBuf> {
    Ok(app_dir()?.join("sandbox-settings").join(name))
}

/// Locked while `sandboxes.json` is changed (by `registry`).
pub(crate) fn registry_lock_file() -> Result<PathBuf> {
    Ok(app_dir()?.join("sandboxes.lock"))
}

/// Locked while sandbox `name` is changed (`sandbox_lock`). Outside its folders: `rm` deletes those.
pub(crate) fn sandbox_lock_file(name: &str) -> Result<PathBuf> {
    Ok(app_dir()?.join("locks").join(format!("{name}.lock")))
}
