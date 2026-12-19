//! Running sandboxes, in `~/Library/Application Support/container-sandbox/sandboxes.json`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sandbox {
    pub id: String,
    pub agent: String,
    pub container_id: String,
}

pub fn path() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME is not set")?;
    Ok(Path::new(&home).join("Library/Application Support/container-sandbox/sandboxes.json"))
}

pub fn list() -> Result<Vec<Sandbox>> {
    read(&path()?)
}

/// Record `sandbox`, replacing any entry with the same id.
pub fn add(sandbox: Sandbox) -> Result<()> {
    let path = path()?;
    let mut sandboxes = read(&path)?;
    sandboxes.retain(|existing| existing.id != sandbox.id);
    sandboxes.push(sandbox);
    write(&path, &sandboxes)
}

pub fn remove(id: &str) -> Result<()> {
    let path = path()?;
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
