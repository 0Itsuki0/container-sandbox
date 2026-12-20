//! The daemon process, both ends: started, stopped and asked for its status; each command's
//! connection to it; and the process itself, which serves those connections, runs the proxy and the
//! host listeners, and keeps settings synced. It exits once no connection is open and no sandbox
//! container runs, for `IDLE_EXIT`.

use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};

use super::sandbox::{Sandboxes, Workspace};
use super::{DaemonRequest, DaemonResponse, PROXY_PORT, host_listeners, launchd};
use crate::egress::Egress;
use crate::paths;

/// How long the daemon stays with no connection and no running sandbox before exiting:
/// lets a relaunch reuse it, and ends a daemon that started but never got a request.
const IDLE_EXIT: Duration = Duration::from_secs(2);
const ACCEPT_POLL: Duration = Duration::from_millis(50);
/// How often an idle daemon asks `container` whether a sandbox still runs.
const RUNNING_CHECK: Duration = Duration::from_secs(2);
/// How often the host's read-only settings are checked for changes.
const SETTINGS_SYNC: Duration = Duration::from_secs(1);

/// One CLI command's connection to the daemon, until `close_session`.
pub struct Session {
    connection: UnixStream,
}

/// Send `request` over `connection`; returns the session and the daemon's response.
pub fn open_session(mut connection: UnixStream, request: &DaemonRequest) -> Result<(Session, DaemonResponse)> {
    writeln!(connection, "{}", serde_json::to_string(request)?)?;
    let mut line = String::new();
    BufReader::new(&connection).read_line(&mut line)?;
    match serde_json::from_str(&line).context("no response from the daemon")? {
        DaemonResponse::Error(error) => Err(anyhow!(error)),
        response => Ok((Session { connection }, response)),
    }
}

/// End the session. If the CLI is killed instead, the OS closes the connection.
pub fn close_session(session: Session) {
    let _ = session.connection.shutdown(Shutdown::Both);
}

/// Connect to the daemon. launchd starts it on the first connection;
/// its job is registered first if it isn't, or if it points at another binary.
pub fn connect_to_daemon() -> Result<UnixStream> {
    launchd::register_job()?;
    let socket = paths::daemon_socket()?;
    UnixStream::connect(&socket).with_context(|| format!("connecting to {}", socket.display()))
}

/// Start the daemon now, setting its job up first if needed.
pub fn start_daemon() -> Result<()> {
    launchd::register_job()?;
    launchd::kickstart()
}

/// Stop the running daemon, and its running sandboxes first: they can't work without it
/// (a restarted daemon has a new CA, and no routes or credentials for them).
/// The next command starts the daemon again.
/// A running sandbox refuses it (nothing stopped) unless `force`: it would lose its work in progress.
pub fn stop_daemon(force: bool) -> Result<()> {
    if launchd::pid()?.is_none() {
        return Ok(());
    }
    let (session, _) = open_session(connect_to_daemon()?, &DaemonRequest::StopAll { force })?;
    close_session(session);
    launchd::kill()
}

pub struct DaemonStatus {
    /// Its process, while it runs.
    pub pid: Option<u32>,
    pub socket: PathBuf,
    pub log: PathBuf,
}

pub fn daemon_status() -> Result<DaemonStatus> {
    Ok(DaemonStatus {
        pid: launchd::pid()?,
        socket: paths::daemon_socket()?,
        log: paths::daemon_log()?,
    })
}

/// The daemon's log.
pub fn log_path() -> Result<PathBuf> {
    paths::daemon_log()
}

/// Run the daemon until it's idle for `IDLE_EXIT`. Started by launchd, which owns its socket and
/// runs one instance at a time.
pub fn run() -> Result<()> {
    std::fs::create_dir_all(paths::app_dir()?)?;
    let listener = launchd::listener()?;
    listener.set_nonblocking(true)?;

    let any = Ipv4Addr::UNSPECIFIED;
    let egress = Arc::new(Egress::start(SocketAddr::from((any, PROXY_PORT)))?);
    let sandboxes = Arc::new(Sandboxes::load(egress.clone())?);
    host_listeners::start(&egress);
    {
        let sandboxes = sandboxes.clone();
        thread::spawn(move || {
            loop {
                thread::sleep(SETTINGS_SYNC);
                sandboxes.mirror_all_read_only_settings();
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

/// One request, its response, then wait until the CLI closes the connection.
fn serve_connection(sandboxes: &Sandboxes, connection: UnixStream) -> Result<()> {
    let mut reader = BufReader::new(connection.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let response = match handle_request(sandboxes, serde_json::from_str(&line)?) {
        Ok(response) => response,
        Err(error) => DaemonResponse::Error(format!("{error:#}")),
    };
    writeln!(&connection, "{}", serde_json::to_string(&response)?)?;
    // Blocks until the CLI is done (or killed).
    let _ = reader.read_line(&mut line);
    Ok(())
}

fn handle_request(sandboxes: &Sandboxes, request: DaemonRequest) -> Result<DaemonResponse> {
    Ok(match request {
        DaemonRequest::PrepareRun {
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
            DaemonResponse::RunPrepared { id, running }
        }
        DaemonRequest::Stop { id } => {
            sandboxes.stop(&id)?;
            DaemonResponse::Done
        }
        DaemonRequest::StopAll { force } => {
            sandboxes.stop_all(force)?;
            DaemonResponse::Done
        }
        DaemonRequest::Rm { id } => {
            sandboxes.rm(&id)?;
            DaemonResponse::Done
        }
        DaemonRequest::Prune => {
            sandboxes.prune()?;
            DaemonResponse::Done
        }
        DaemonRequest::List => DaemonResponse::Sandboxes(sandboxes.ls()?),
    })
}
