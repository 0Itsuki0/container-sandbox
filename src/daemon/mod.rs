//! The daemon: one per machine, like sbx's `sandboxd`. Owns the proxy, open-url, the sandboxes'
//! networks, containers and registry. Each CLI command is one connection: a request, a reply,
//! then the connection stays open until the CLI is done (an attached run: until the agent exits).
//!
//! - `client`: the CLI side
//! - `launchd`: the daemon's launchd job and socket
//! - `service`: the daemon process
//! - `sandbox`, `mirror`, `open_url`, `clipboard`, `host_paths`: what the daemon does
//! - `host_http`: the HTTP the open-url, clipboard and host-paths listeners speak

mod client;
mod clipboard;
mod host_http;
mod host_paths;
mod launchd;
mod mirror;
mod open_url;
mod sandbox;
mod service;

use std::fmt;
use std::path::PathBuf;

use chrono::{DateTime, Utc};

use serde::{Deserialize, Serialize};

pub use client::{
    DaemonStatus, Session, close_session, connect_to_daemon, daemon_status, log_path, open_session,
    start_daemon, stop_daemon,
};
pub use service::run;

/// The proxy, on every sandbox network's gateway.
const PROXY_PORT: u16 = 3128;
/// The open-url listener, next to the proxy.
const OPEN_URL_PORT: u16 = 3129;
/// The clipboard listener, for the container's `clipboard-bridge` and clipboard helpers.
const CLIPBOARD_PORT: u16 = 3130;
/// The listener for files a prompt names on the Mac.
const HOST_PATHS_PORT: u16 = 3131;
/// The clipboard listener's endpoints, as Docker's `clipboard-bridge` calls them.
/// `{"type":"image/png"}` → the Mac clipboard's PNG, empty when it holds none.
const CLIPBOARD_READ_PATH: &str = "/_sbx/clipboard";
/// `{"text":…}`, or the text itself as `text/plain` → onto the Mac clipboard.
const CLIPBOARD_WRITE_PATH: &str = "/_sbx/clipboard-write";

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
pub enum DaemonReply {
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
