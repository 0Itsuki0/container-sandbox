//! The daemon: one per machine, like sbx's `sandboxd`. Owns the proxy, open-url, the sandboxes'
//! networks, containers and registry. Each CLI command is one connection: a request, a reply,
//! then the connection stays open until the CLI is done (an attached run: until the agent exits).
//!
//! - `client`: the CLI side
//! - `launchd`: the daemon's launchd job and socket
//! - `service`: the daemon process
//! - `sandbox`, `mirror`, `open_url`: what the daemon does

mod client;
mod launchd;
mod mirror;
mod open_url;
mod sandbox;
mod service;

use std::path::PathBuf;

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

#[derive(Serialize, Deserialize)]
pub enum Request {
    /// Create sandbox `name` (or a new uuid) if missing, and write its `start.sh`.
    /// `detach`: the task for a headless run. `workspace`: mounted at the same path.
    /// `config_home`: the agent's host config dir, chosen by the CLI.
    Run {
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
    /// Refused while one runs a detached task, unless `force`: that would lose the task.
    StopAll { force: bool },
    Rm { id: String },
    /// `rm` every stopped sandbox.
    Prune,
    Ls,
}

#[derive(Serialize, Deserialize)]
pub enum Reply {
    /// Ready to `container start`. `running`: already running (a detached task).
    Run { id: String, running: bool },
    Ls(Vec<SandboxStatus>),
    Done,
    Error(String),
}

#[derive(Serialize, Deserialize)]
pub struct SandboxStatus {
    pub id: String,
    pub agent: String,
    pub state: String,
    pub created: String,
    pub workspace: String,
    pub read_only: bool,
    pub config_home: String,
}
