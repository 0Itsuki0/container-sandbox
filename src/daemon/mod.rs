//! The daemon: one per machine, like sbx's `sandboxd`. Owns the proxy, open-url, the sandboxes'
//! networks, containers and registry. Each CLI command is one connection: a request, a reply,
//! then the connection stays open until the CLI is done (an attached run: until the agent exits).
//! launchd owns its socket and starts it on the first connection; it exits once no connection is
//! open and no sandbox container runs, for `IDLE_EXIT`.

mod client;
mod mirror;
mod open_url;
mod sandbox;

use std::ffi::{CString, c_char, c_int, c_void};
use std::os::fd::FromRawFd;
use std::ptr;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::egress::Egress;
use crate::paths;
use sandbox::{Sandboxes, Workspace};

pub use client::{
    DaemonStatus, Session, close_session, connect_to_daemon, daemon_status, open_session, start_daemon,
    stop_daemon,
};

/// The daemon's log.
pub fn log_path() -> Result<PathBuf> {
    paths::daemon_log()
}

/// The proxy, on every sandbox network's gateway.
pub const PROXY_PORT: u16 = 3128;
/// The open-url listener, next to the proxy.
pub const OPEN_URL_PORT: u16 = 3129;
/// The daemon's launchd job; also the binary's signing identifier.
pub const LAUNCHD_LABEL: &str = "itsuki.enjoy.container-sandbox";
/// The socket's name in the job's plist.
const LAUNCHD_SOCKET: &str = "Listeners";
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

/// Run the daemon until it's idle for `IDLE_EXIT`. Started by launchd, which owns its socket and
/// runs one instance at a time.
pub fn run() -> Result<()> {
    std::fs::create_dir_all(paths::app_dir()?)?;
    let listener = launchd_listener()?;
    listener.set_nonblocking(true)?;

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
                // launchd keeps the socket listening: a connection arriving now waits for the
                // next instance, which launchd starts for it.
                if idle_since.elapsed() >= IDLE_EXIT {
                    return Ok(());
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
}

unsafe extern "C" {
    /// `<launch.h>`: the sockets launchd opened for this job, by their name in the plist.
    fn launch_activate_socket(name: *const c_char, fds: *mut *mut c_int, count: *mut usize) -> c_int;
    fn free(pointer: *mut c_void);
}

/// The listening socket launchd opened for this job (plist `Sockets` → `LAUNCHD_SOCKET`).
fn launchd_listener() -> Result<UnixListener> {
    let name = CString::new(LAUNCHD_SOCKET)?;
    let (mut fds, mut count): (*mut c_int, usize) = (ptr::null_mut(), 0);
    // SAFETY: `name` is a valid C string; on success launchd hands over a `malloc`ed array of
    // `count` descriptors, freed below.
    let error = unsafe { launch_activate_socket(name.as_ptr(), &mut fds, &mut count) };
    ensure!(
        error == 0,
        "no socket from launchd ({}): the daemon is started by launchd, not by hand",
        io::Error::from_raw_os_error(error)
    );
    // SAFETY: `fds` holds `count` descriptors that are now this process's.
    let descriptors = unsafe { std::slice::from_raw_parts(fds, count) }.to_vec();
    unsafe { free(fds.cast()) };
    let fd = *descriptors.first().context("launchd handed over no socket")?;
    // SAFETY: a listening Unix socket launchd opened for this process, owned from here on.
    Ok(unsafe { UnixListener::from_raw_fd(fd) })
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
            config_home,
        } => {
            let workspace = Workspace {
                path: workspace,
                read_only,
                config_home,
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
        Request::StopAll { force } => {
            sandboxes.stop_all(force)?;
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
