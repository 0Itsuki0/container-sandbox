//! Every sandbox, running or stopped, in `~/Library/Application Support/container-sandbox/sandboxes.json`.
//! Changed by the daemon (`run`) and the CLI (`rm`), read by both: each change takes the registry's
//! own lock around reading, changing and writing it; written atomically, so a reader never sees it
//! half-written.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{PortMapping, Volume};
use crate::paths;
use crate::file_lock::lock_file;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Sandbox {
    /// What the user names it (`--name`, default a uuid); its network and folders are keyed by it.
    /// `id` before names and container ids were separate.
    #[serde(alias = "id")]
    pub(crate) name: String,
    /// Its container's id (`container create --name`): a uuid. The container belongs to the sandbox
    /// and can be recreated, under a new id if this one is taken.
    #[serde(default)]
    pub(crate) container_id: String,
    pub(crate) agent: String,
    pub(crate) created: DateTime<Utc>,
    /// The sandbox's last session, resumed by its next run.
    pub(crate) session_id: String,
    /// The host directory mounted at the same path in the container.
    pub(crate) workspace: PathBuf,
    pub(crate) read_only: bool,
    /// The agent's host config dir the sandbox uses (Claude: `CLAUDE_CONFIG_DIR` / `~/.claude`).
    /// Empty for sandboxes made before it was kept.
    #[serde(default)]
    pub(crate) config_home: PathBuf,
    /// Published on this Mac while it runs; read when a run starts.
    #[serde(default)]
    pub(crate) ports: Vec<PortMapping>,
    /// The user's mounts (`-v`), fixed when it was created; also when its container is recreated.
    #[serde(default)]
    pub(crate) volumes: Vec<Volume>,
    /// Set by `run --rm` for the run in progress: removed when its agent exits by itself (a stop
    /// asked for keeps it). Kept here, not only in the daemon: a restarted daemon still knows.
    #[serde(default)]
    pub(crate) remove_after_run: bool,
}

/// Sandbox `name`, if there is one.
pub(crate) fn find(name: &str) -> Result<Option<Sandbox>> {
    Ok(list()?.into_iter().find(|sandbox| sandbox.name == name))
}

pub(crate) fn list() -> Result<Vec<Sandbox>> {
    read(&paths::registry_file()?)
}

/// Record `sandbox`, replacing any entry with the same name.
pub(crate) fn add(sandbox: Sandbox) -> Result<()> {
    let _lock = lock_file(&paths::registry_lock_file()?)?;
    let path = paths::registry_file()?;
    let mut sandboxes = read(&path)?;
    sandboxes.retain(|existing| existing.name != sandbox.name);
    sandboxes.push(sandbox);
    write(&path, &sandboxes)
}

pub(crate) fn remove(name: &str) -> Result<()> {
    let _lock = lock_file(&paths::registry_lock_file()?)?;
    let path = paths::registry_file()?;
    let mut sandboxes = read(&path)?;
    sandboxes.retain(|existing| existing.name != name);
    write(&path, &sandboxes)
}

fn read(path: &Path) -> Result<Vec<Sandbox>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let mut sandboxes: Vec<Sandbox> = serde_json::from_slice(&bytes)?;
            // Recorded before container ids were separate: the container was named after the sandbox.
            for sandbox in &mut sandboxes {
                if sandbox.container_id.is_empty() {
                    sandbox.container_id = sandbox.name.clone();
                }
            }
            Ok(sandboxes)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn write(path: &Path, sandboxes: &[Sandbox]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Written aside, then renamed over: a reader never sees it half-written.
    let staging = path.with_extension("json.writing");
    std::fs::write(&staging, serde_json::to_vec_pretty(sandboxes)?)?;
    std::fs::rename(&staging, path)?;
    Ok(())
}
