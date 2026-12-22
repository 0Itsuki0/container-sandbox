//! The agents a sandbox can run.

mod claude;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::credential::ServiceAuth;
use claude::Claude;

/// How the agent runs. Follows how its container is started.
pub enum StartMode<'a> {
    /// Container attached: someone works with it.
    Interactive,
    /// Container detached: work `prompt`, then exit.
    Detached { prompt: &'a str },
}

/// A host path shared with the agent's container, at `in_config_dir` under the agent's config dir
/// there. That dir is the sandbox's own config folder, with the shared paths linked into it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Mount {
    pub(crate) host: PathBuf,
    /// Relative to the agent's config dir in the container.
    pub(crate) in_config_dir: PathBuf,
    pub(crate) sharing: Sharing,
}

/// How a `Mount` is shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sharing {
    /// Read-only, linked whole: a file, or a folder whose files refer to each other.
    ReadOnly,
    /// A folder whose files (and folders) are each linked read-only; the sandbox can add its own beside them,
    /// and its own win a name clash.
    ReadOnlyPerFile,
    /// Read-write: the sandbox's writes reach the host. A folder, created on the host if missing (a
    /// mount source must exist). Not a file: a single-file mount breaks on a rename-save, and a
    /// missing path doesn't say which to create.
    ReadWrite,
}

/// An agent is its own service's auth, plus how it starts in the container.
pub trait AgentProvider: ServiceAuth {
    /// The image the agent's container runs.
    fn image(&self) -> &'static str;

    /// An id for a new session, in the agent's format. Marks this run as starting it: without a
    /// call, `startup_script` resumes the session it's given.
    fn new_session_id(&self) -> String;

    /// The container's shell script: put the agent in its credential's auth mode, then exec it in
    /// `mode`, in session `session_id` (new, if from `new_session_id`, else resumed), with
    /// `sandbox_settings` (the sandbox's own, from `sandbox_settings_file`) layered over the host's.
    fn startup_script(&self, mode: &StartMode, session_id: &str, sandbox_settings: Option<&Value>) -> Result<String>;

    /// The file in the sandbox's own config folder holding the sandbox's own settings, which the
    /// agent layers over the host agent config's; `None`: the agent has no such file.
    fn sandbox_settings_file(&self) -> Option<&'static str>;

    /// The agent's config dir in the container: a shell expression, evaluated by `start.sh` in the
    /// container's environment, as the agent itself resolves it.
    fn config_dir_in_container(&self) -> &'static str;

    /// The agent's config dir on the host, from this process's environment.
    /// Called by the CLI, so the current command's environment decides.
    fn config_home(&self) -> Result<PathBuf>;

    /// The settings under `config_home` to share with a sandbox whose workspace is `workspace`.
    /// Read-write ones must be folders (see `Sharing::ReadWrite`).
    fn host_agent_config_mounts(&self, config_home: &Path, workspace: &Path) -> Vec<Mount>;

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
