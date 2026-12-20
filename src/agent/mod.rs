//! The agents a sandbox can run.

mod claude;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::egress::{Claude, ServiceAuth};

/// How the agent starts. Follows how its container is started.
pub enum StartMode<'a> {
    /// Container attached, no session to resume: a new session, as `session_id`.
    Interactive { session_id: &'a str },
    /// Container attached: continue the sandbox's last session, `session_id`.
    Resume { session_id: &'a str },
    /// Container detached: work `prompt` as `session_id`, then exit.
    Detached { prompt: &'a str, session_id: &'a str },
}

/// A host path mounted into the agent's container.
/// Read-write: a folder, created on the host if missing (a mount source must exist). Not a file: a
/// single-file mount breaks on a rename-save, and a missing path doesn't say which to create.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Mount {
    pub(crate) host: PathBuf,
    pub(crate) container: PathBuf,
    pub(crate) read_only: bool,
}

/// An agent is its own service's auth, plus how it starts in the container.
pub trait AgentProvider: ServiceAuth {
    /// The image the agent's container runs.
    fn image(&self) -> &'static str;

    /// The container's shell script: put the agent in its credential's auth mode, then exec it in `mode`.
    fn startup_script(&self, mode: &StartMode) -> String;

    /// The agent's config dir on the host, from this process's environment.
    /// Called by the CLI, so the current command's environment decides.
    fn config_home(&self) -> Result<PathBuf>;

    /// The settings under `config_home` to share with a sandbox whose workspace is `workspace`.
    /// Read-write ones must be folders (see `Mount`).
    fn setting_mounts(&self, config_home: &Path, workspace: &Path) -> Vec<Mount>;

    /// Whether session `session_id` of `workspace` exists under `config_home`, so it can be resumed.
    fn session_exists(&self, config_home: &Path, workspace: &Path, session_id: &str) -> bool;
}

/// Each agent's name, and how to make it from an optional API key.
/// A constructor, not an instance: each run's agent holds its own credential.
pub static ALL: &[(&str, fn(Option<&str>) -> Arc<dyn AgentProvider>)] =
    &[("claude", |api_key| Arc::new(Claude::new(api_key)))];

pub fn get(agent: &str, api_key: Option<&str>) -> Option<Arc<dyn AgentProvider>> {
    ALL.iter()
        .find(|(name, _)| *name == agent)
        .map(|(_, new)| new(api_key))
}
