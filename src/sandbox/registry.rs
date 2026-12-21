//! Every sandbox, running or stopped: one file per sandbox, `registry/<name>.json` under
//! `~/Library/Application Support/container-sandbox`. Not in the sandbox's own folder: that one is
//! mounted into its container, which must not edit its own entry (say, add a volume).
//! Written only under the sandbox's lock (`lock`), so no lock of its own; written aside then renamed
//! over, so a reader never sees it half-written.

use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{PortMapping, Volume, ensure_valid_name};
use crate::egress::NetworkPolicy;
use crate::paths;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Sandbox {
    /// What the user names it (`--name`, default a uuid); its file, network and folders are keyed by it.
    pub(crate) name: String,
    /// Its container's id (`container create --name`): a uuid. The container belongs to the sandbox
    /// and can be recreated, under a new id if this one is taken.
    pub(crate) container_id: String,
    pub(crate) agent: String,
    pub(crate) created: DateTime<Utc>,
    /// The sandbox's last session, resumed by its next run.
    pub(crate) session_id: String,
    /// The host directory mounted at the same path in the container.
    pub(crate) workspace: PathBuf,
    pub(crate) read_only: bool,
    /// The agent's host config dir the sandbox uses (Claude: `CLAUDE_CONFIG_DIR` / `~/.claude`).
    pub(crate) config_home: PathBuf,
    /// Published on this Mac while it runs; read when a run starts.
    pub(crate) ports: Vec<PortMapping>,
    /// The user's mounts (`-v`), built into its container.
    pub(crate) volumes: Vec<Volume>,
    /// Which hosts it may reach (`--network`); read when a run starts, like `ports`.
    pub(crate) network: NetworkPolicy,
    /// Set by `run --rm` for the run in progress: removed when its agent exits by itself (a stop
    /// asked for keeps it). Kept here, not only in the daemon: a restarted daemon still knows.
    pub(crate) remove_after_run: bool,
}

/// Sandbox `name`, if there is one.
pub(crate) fn find(name: &str) -> Result<Option<Sandbox>> {
    match std::fs::read(entry_path(name)?) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).with_context(|| format!("sandbox {name}'s entry"))?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Every sandbox, by name.
pub(crate) fn list() -> Result<Vec<Sandbox>> {
    let entries = match std::fs::read_dir(paths::registry_dir()?) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut sandboxes = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == "json") {
            sandboxes.push(serde_json::from_slice(&std::fs::read(&path)?).with_context(|| format!("{}", path.display()))?);
        }
    }
    sandboxes.sort_by(|a: &Sandbox, b: &Sandbox| a.name.cmp(&b.name));
    Ok(sandboxes)
}

/// Record `sandbox`, replacing its entry. Under its lock.
pub(crate) fn add(sandbox: Sandbox) -> Result<()> {
    let path = entry_path(&sandbox.name)?;
    std::fs::create_dir_all(paths::registry_dir()?)?;
    // Written aside, then renamed over: a reader never sees it half-written.
    let staging = path.with_extension("json.writing");
    std::fs::write(&staging, serde_json::to_vec_pretty(&sandbox)?)?;
    std::fs::rename(&staging, path)?;
    Ok(())
}

/// Remove sandbox `name`'s entry. Under its lock.
pub(crate) fn remove(name: &str) -> Result<()> {
    match std::fs::remove_file(entry_path(name)?) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn entry_path(name: &str) -> Result<PathBuf> {
    ensure_valid_name(name)?;
    Ok(paths::registry_dir()?.join(format!("{name}.json")))
}
