//! The daemon: one per machine, like sbx's `sandboxd`. Owns the egress proxy (with each sandbox's
//! credential route), the host listeners, and which sandboxes run; prepares a sandbox's run through
//! `sandbox::setup`. Each CLI command is one connection: a request, a response, then the connection
//! stays open until the CLI is done (an attached run: until the agent exits).
//!
//! - `daemon_process`: the daemon process, both ends: start, stop, status, connections, and the process
//! - `launchd`: the daemon's launchd job and socket
//! - `host_listeners`: what sandboxes ask of the Mac (open-url, clipboard, file requests)
//! - `port_relays`: a running sandbox's published ports
//! - `host_agent_config_watcher`: running sandboxes' host agent config kept in sync with the Mac, on changes
//! - `egress_proxy`: the egress proxy every sandbox's traffic goes out through

mod daemon_process;
mod host_listeners;
mod launchd;
mod port_relays;
mod host_agent_config_watcher;
mod egress_proxy;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};


pub use daemon_process::{
    Session, close_session, connect_to_daemon, forget_sandbox, open_session, print_daemon_log,
    print_daemon_status, run, start_daemon, stop_daemon,
};
pub(crate) use host_listeners::HostListeners;
pub(crate) use egress_proxy::{EGRESS_PROXY_PORT, Subnet};

#[derive(Serialize, Deserialize)]
pub enum DaemonRequest {
    /// Write sandbox `name`'s files for this run (the CLI created it), and add its proxy route; the
    /// CLI starts it. `api_key`: this run's, from the CLI's shell. `detach_task`: the task for a
    /// detached run. `notify_on_exit`: with `detach_task`, a notification when its agent exits by
    /// itself. `config_home`: the agent's host config dir, chosen by the CLI.
    PrepareRun {
        name: String,
        agent: String,
        api_key: Option<String>,
        detach_task: Option<String>,
        notify_on_exit: bool,
        /// Remove the sandbox when this run's agent exits by itself (`run --rm`).
        remove_after_run: bool,
        config_home: PathBuf,
    },
    /// Stop every running sandbox: before the daemon stops, as they can't work without it.
    /// Refused while one is running, unless `force`: that would lose its work in progress.
    StopAll { force: bool },
    /// Drop what the daemon holds of sandbox `name` (its proxy route, its running entry), before
    /// the CLI stops or removes it: a stop asked for doesn't notify.
    Forget { name: String },
}

#[derive(Serialize, Deserialize)]
pub enum DaemonResponse {
    /// Ready to `container start container_id`. `running`: already running (a detached task).
    RunPrepared { container_id: String, running: bool },
    /// The sandboxes `StopAll` stopped.
    AllStopped { names: Vec<String> },
    Done,
    Error(String),
}
