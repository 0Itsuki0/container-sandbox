//! The daemon: one per machine, like sbx's `sandboxd`. Owns the egress proxy (with each sandbox's
//! credential route), the host listeners, and which sandboxes run; prepares a sandbox's run through
//! `sandbox::setup`. Each CLI command is one connection: a request, a response, then the connection
//! stays open until the CLI is done (an attached run: until the agent exits).
//!
//! - `daemon_process`: the daemon process, both ends: start, stop, status, connections, and the process
//! - `launchd`: the daemon's launchd job and socket
//! - `host_listeners`: what sandboxes ask of the Mac (open-url, clipboard, file requests)
//! - `port_relays`: a running sandbox's published ports

mod daemon_process;
mod host_listeners;
mod launchd;
mod port_relays;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::egress::NetworkPolicy;
use crate::sandbox::{PortMapping, Volume};

pub use daemon_process::{
    DaemonStatus, Session, close_session, connect_to_daemon, daemon_status, log_path, open_session,
    forget_sandbox, run, start_daemon, stop_daemon,
};

#[derive(Serialize, Deserialize)]
pub enum DaemonRequest {
    /// Create sandbox `name` (or a new uuid) if missing, and write its `start.sh`; the CLI starts it.
    /// `detach_task`: the task for a detached run. `notify_on_exit`: with `detach_task`, a notification when
    /// its agent exits by itself. `workspace`: mounted at the same path.
    /// `config_home`: the agent's host config dir, chosen by the CLI.
    PrepareRun {
        name: Option<String>,
        agent: String,
        api_key: Option<String>,
        detach_task: Option<String>,
        notify_on_exit: bool,
        /// For a new sandbox, like `read_only`: an existing one keeps its own.
        ports: Vec<PortMapping>,
        /// The user's mounts, resolved. For a new sandbox, like `ports`.
        volumes: Vec<Volume>,
        /// For a new sandbox, like `ports`.
        network: NetworkPolicy,
        /// Remove the sandbox when this run's agent exits by itself (`run --rm`).
        remove_after_run: bool,
        workspace: PathBuf,
        read_only: bool,
        config_home: PathBuf,
    },
    /// Stop every running sandbox: before the daemon stops, as they can't work without it.
    /// Refused while one is running, unless `force`: that would lose its work in progress.
    StopAll { force: bool },
    /// Change stopped sandbox `name`'s settings (`update`); each `None` keeps its own. Volumes are
    /// resolved.
    Update {
        name: String,
        read_only: Option<bool>,
        volumes: Option<Vec<Volume>>,
        ports: Option<Vec<PortMapping>>,
        network: Option<NetworkPolicy>,
    },
    /// Drop what the daemon holds of sandbox `name` (its proxy route, its running entry), before
    /// the CLI stops or removes it: a stop asked for doesn't notify.
    Forget { name: String },
}

#[derive(Serialize, Deserialize)]
pub enum DaemonResponse {
    /// Ready to `container start container_id`. `running`: already running (a detached task).
    RunPrepared { name: String, container_id: String, running: bool },
    /// `container_rebuilt`: its container was rebuilt (what was installed in it is gone).
    Updated { container_rebuilt: bool },
    /// The sandboxes `StopAll` stopped.
    AllStopped { names: Vec<String> },
    Done,
    Error(String),
}
