//! The daemon: one per machine, like sbx's `sandboxd`. Owns the proxy, the host listeners, the
//! sandboxes' networks, containers and registry. Each CLI command is one connection: a request, a response,
//! then the connection stays open until the CLI is done (an attached run: until the agent exits).
//!
//! - `daemon_process`: the daemon process, both ends: start, stop, status, connections, and the process
//! - `launchd`: the daemon's launchd job and socket
//! - `sandbox`, `mirror`: sandboxes and their settings
//! - `host_listeners`: what sandboxes ask of the Mac (open-url, clipboard, file requests)

mod daemon_process;
mod host_listeners;
mod launchd;
mod mirror;
mod sandbox;

use std::fmt;
use std::path::PathBuf;

use chrono::{DateTime, Utc};

use serde::{Deserialize, Serialize};

pub use daemon_process::{
    DaemonStatus, Session, close_session, connect_to_daemon, daemon_status, log_path, open_session,
    run, start_daemon, stop_daemon,
};

/// The proxy, on every sandbox network's gateway.
const PROXY_PORT: u16 = 3128;

#[derive(Serialize, Deserialize)]
pub enum DaemonRequest {
    /// Create sandbox `name` (or a new uuid) if missing, and write its `start.sh`; the CLI starts it.
    /// `detach`: the task for a detached run. `workspace`: mounted at the same path.
    /// `config_home`: the agent's host config dir, chosen by the CLI.
    PrepareRun {
        name: Option<String>,
        agent: String,
        api_key: Option<String>,
        detach: Option<String>,
        workspace: PathBuf,
        read_only: bool,
        config_home: PathBuf,
    },
    Stop { id: String },
    /// Stop every running sandbox: before the daemon stops, as they can't work without it.
    /// Refused while one is running, unless `force`: that would lose its work in progress.
    StopAll { force: bool },
    Rm { id: String },
    /// `rm` every stopped sandbox.
    Prune,
    List,
}

#[derive(Serialize, Deserialize)]
pub enum DaemonResponse {
    /// Ready to `container start`. `running`: already running (a detached task).
    RunPrepared { id: String, running: bool },
    Sandboxes(Vec<SandboxStatus>),
    Done,
    Error(String),
}

#[derive(Serialize, Deserialize)]
pub struct SandboxStatus {
    pub id: String,
    pub agent: String,
    pub state: ContainerState,
    pub created: DateTime<Utc>,
    pub workspace: PathBuf,
    pub read_only: bool,
    pub config_home: PathBuf,
}

/// A sandbox container's state, as `container` reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerState {
    Running,
    Stopping,
    Stopped,
    /// Any other state `container` reports.
    #[default]
    #[serde(other)]
    Unknown,
}

impl fmt::Display for ContainerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Unknown => "unknown",
        })
    }
}
