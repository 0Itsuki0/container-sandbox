//! The daemon: one per machine, like sbx's `sandboxd`. Owns the proxy, open-url, the sandboxes'
//! networks, containers and registry. Each CLI command is one connection: a request, a reply,
//! then the connection stays open until the CLI is done (an attached run: until the agent exits).
//! The daemon exits once no connection is open and no sandbox container runs, for `IDLE_EXIT`.

mod client;
mod mirror;
mod open_url;
mod sandbox;

use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::agent::Mount;
use crate::egress::Egress;
use crate::paths;
use sandbox::{Sandboxes, Workspace};

pub use client::{Session, close_session, connect_or_start_daemon, open_session};

/// The proxy, on every sandbox network's gateway.
pub const PROXY_PORT: u16 = 3128;
/// The open-url listener, next to the proxy.
pub const OPEN_URL_PORT: u16 = 3129;
/// Where `paths::sandbox_dir(id)` appears in the container.
pub const CONTAINER_MOUNT_DIR: &str = "/mnt/container-sandbox";
/// Where `paths::settings_mirror_dir(id)` appears in the container, read-only.
pub const CONTAINER_SETTINGS_DIR: &str = "/mnt/container-sandbox-settings";

/// How long the daemon stays with no connection and no running sandbox before exiting:
/// lets a relaunch reuse it, and ends a daemon that started but never got a request.
const IDLE_EXIT: Duration = Duration::from_secs(2);
const ACCEPT_POLL: Duration = Duration::from_millis(50);
/// How often an idle daemon asks `container` whether a sandbox still runs.
const RUNNING_CHECK: Duration = Duration::from_secs(2);
/// How often the host's read-only settings are checked for changes.
const SETTINGS_SYNC: Duration = Duration::from_secs(1);

#[derive(Serialize, Deserialize)]
pub enum Request {
    /// Create sandbox `name` (or a new uuid) if missing, and write its `start.sh`.
    /// `detach`: the task for a headless run. `workspace`: mounted at the same path.
    /// `setting_mounts`: from the CLI's environment; used when the sandbox is created.
    Run {
        name: Option<String>,
        agent: String,
        api_key: Option<String>,
        detach: Option<String>,
        workspace: PathBuf,
        read_only: bool,
        setting_mounts: Vec<Mount>,
    },
    Stop { id: String },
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
}

/// Run the daemon until it's idle for `IDLE_EXIT`.
pub fn run() -> Result<()> {
    std::fs::create_dir_all(paths::app_dir()?)?;
    let lock = File::create(paths::daemon_lock()?)?;
    // Blocks while another daemon runs or is exiting; then this one takes over.
    lock.lock()?;

    let any = Ipv4Addr::UNSPECIFIED;
    let egress = Arc::new(Egress::start(SocketAddr::from((any, PROXY_PORT)))?);
    let sandboxes = Arc::new(Sandboxes::load(egress.clone())?);
    {
        let egress = egress.clone();
        thread::spawn(move || open_url::serve(SocketAddr::from((any, OPEN_URL_PORT)), &egress));
    }
    {
        let sandboxes = sandboxes.clone();
        thread::spawn(move || {
            loop {
                thread::sleep(SETTINGS_SYNC);
                sandboxes.sync_settings();
            }
        });
    }

    let open = Arc::new(Mutex::new(0usize));
    let socket = paths::daemon_socket()?;
    // Stale from a dead daemon; safe to remove while holding the lock.
    let _ = std::fs::remove_file(&socket);
    let mut listener = bind_socket(&socket)?;
    let mut idle_since = Instant::now();
    let mut next_check = Instant::now();
    loop {
        match listener.accept() {
            Ok((connection, _)) => start_connection(&sandboxes, &open, connection)?,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL);
                if Instant::now() < next_check {
                    continue;
                }
                next_check = Instant::now() + RUNNING_CHECK;
                if *open.lock().unwrap() > 0 || sandboxes.any_running()? {
                    idle_since = Instant::now();
                    continue;
                }
                if idle_since.elapsed() < IDLE_EXIT {
                    continue;
                }
                // No new CLI can reach this daemon now; one that tries starts a new daemon,
                // which waits for this one's lock.
                let _ = std::fs::remove_file(&socket);
                // Connected before the removal: still this daemon's to serve.
                let mut served = false;
                while let Ok((connection, _)) = listener.accept() {
                    start_connection(&sandboxes, &open, connection)?;
                    served = true;
                }
                if !served {
                    drop(lock);
                    return Ok(());
                }
                listener = bind_socket(&socket)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn bind_socket(socket: &Path) -> Result<UnixListener> {
    let listener = UnixListener::bind(socket)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Serve `connection` on its own thread, counted in `open` while it lasts.
fn start_connection(
    sandboxes: &Arc<Sandboxes>,
    open: &Arc<Mutex<usize>>,
    connection: UnixStream,
) -> Result<()> {
    // Accepted from a non-blocking listener: macOS hands it over non-blocking too.
    connection.set_nonblocking(false)?;
    *open.lock().unwrap() += 1;
    let (sandboxes, open) = (sandboxes.clone(), open.clone());
    thread::spawn(move || {
        if let Err(error) = serve_connection(&sandboxes, connection) {
            eprintln!("request failed: {error:#}");
        }
        *open.lock().unwrap() -= 1;
    });
    Ok(())
}

/// One request, its reply, then wait until the CLI closes the connection.
fn serve_connection(sandboxes: &Sandboxes, connection: UnixStream) -> Result<()> {
    let mut reader = BufReader::new(connection.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let reply = match handle_request(sandboxes, serde_json::from_str(&line)?) {
        Ok(reply) => reply,
        Err(error) => Reply::Error(format!("{error:#}")),
    };
    writeln!(&connection, "{}", serde_json::to_string(&reply)?)?;
    // Blocks until the CLI is done (or killed).
    let _ = reader.read_line(&mut line);
    Ok(())
}

fn handle_request(sandboxes: &Sandboxes, request: Request) -> Result<Reply> {
    Ok(match request {
        Request::Run {
            name,
            agent,
            api_key,
            detach,
            workspace,
            read_only,
            setting_mounts,
        } => {
            let workspace = Workspace {
                path: workspace,
                read_only,
                setting_mounts,
            };
            let (id, running) = sandboxes.prepare_run(
                name,
                &agent,
                api_key.as_deref(),
                detach.as_deref(),
                &workspace,
            )?;
            Reply::Run { id, running }
        }
        Request::Stop { id } => {
            sandboxes.stop(&id)?;
            Reply::Done
        }
        Request::Rm { id } => {
            sandboxes.rm(&id)?;
            Reply::Done
        }
        Request::Prune => {
            sandboxes.prune()?;
            Reply::Done
        }
        Request::Ls => Reply::Ls(sandboxes.ls()?),
    })
}
