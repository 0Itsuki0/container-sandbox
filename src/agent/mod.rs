//! The agents a sandbox can run.

mod claude;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::egress::{Claude, ServiceAuth};

/// How the agent starts. Follows how its container is started.
pub enum StartMode<'a> {
    /// Container attached, no earlier session: the agent as normal.
    Interactive,
    /// Container attached: continue `session_id`, the detached run's conversation.
    Resume { session_id: &'a str },
    /// Container detached: work `prompt` headless as `session_id`, then exit.
    Headless { prompt: &'a str, session_id: &'a str },
}

/// A host path mounted into the agent's container.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Mount {
    pub host: PathBuf,
    pub container: PathBuf,
    pub read_only: bool,
}

/// An agent is its own service's auth, plus how it starts in the container.
pub trait AgentProvider: ServiceAuth {
    /// The image the agent's container runs.
    fn image(&self) -> &'static str;

    /// The container's shell script: put the agent in its credential's auth mode, then exec it in `mode`.
    fn startup_script(&self, mode: &StartMode) -> String;

    /// The host's global settings to share with a sandbox whose workspace is `workspace`.
    /// Called by the CLI: it reads the CLI's environment (e.g. `CLAUDE_CONFIG_DIR`).
    fn setting_mounts(&self, workspace: &Path) -> Result<Vec<Mount>>;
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
