//! Every sandbox, running or stopped, in `~/Library/Application Support/container-sandbox/sandboxes.json`.
//! Written by the daemon only.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::paths;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Sandbox {
    /// Also its container's id: the container runs with `--name <id>`.
    pub(crate) id: String,
    pub(crate) agent: String,
    pub(crate) image: String,
    pub(crate) created: DateTime<Utc>,
    /// The last detached run's session, resumed by the next attached run.
    pub(crate) session_id: Option<String>,
    /// The host directory mounted at the same path in the container.
    pub(crate) workspace: PathBuf,
    pub(crate) read_only: bool,
    /// The agent's host config dir the sandbox uses (Claude: `CLAUDE_CONFIG_DIR` / `~/.claude`).
    /// Empty for sandboxes made before it was kept.
    #[serde(default)]
    pub(crate) config_home: PathBuf,
    /// Its last start was `--detach`: while running, it's working on a detached task.
    #[serde(default)]
    pub(crate) detached: bool,
}

pub(crate) fn list() -> Result<Vec<Sandbox>> {
    read(&paths::registry_file()?)
}

/// Record `sandbox`, replacing any entry with the same id.
pub(crate) fn add(sandbox: Sandbox) -> Result<()> {
    let path = paths::registry_file()?;
    let mut sandboxes = read(&path)?;
    sandboxes.retain(|existing| existing.id != sandbox.id);
    sandboxes.push(sandbox);
    write(&path, &sandboxes)
}

pub(crate) fn remove(id: &str) -> Result<()> {
    let path = paths::registry_file()?;
    let mut sandboxes = read(&path)?;
    sandboxes.retain(|existing| existing.id != id);
    write(&path, &sandboxes)
}

fn read(path: &Path) -> Result<Vec<Sandbox>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn write(path: &Path, sandboxes: &[Sandbox]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_vec_pretty(sandboxes)?)?;
    Ok(())
}
