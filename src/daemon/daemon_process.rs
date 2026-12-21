//! The daemon process, both ends: started, stopped and asked for its status; each command's
//! connection to it; and the process itself, which serves those connections, runs the proxy and the
//! host listeners, and keeps settings synced. It exits once no connection is open and no sandbox
//! container runs, for `IDLE_EXIT`.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};

use super::host_listeners::{self, HostListeners};
use super::port_relays::{self, PortRelay};
use super::{DaemonRequest, DaemonResponse, launchd};
use crate::agent;
use crate::egress::{Egress, PROXY_PORT};
use crate::paths;
use crate::sandbox::PortMapping;
use crate::sandbox::sandbox_process;
use crate::sandbox::setup::{self, SettingsUpdate, Workspace};

/// How long the daemon stays with no connection and no running sandbox before exiting:
/// lets a relaunch reuse it, and ends a daemon that started but never got a request.
const IDLE_EXIT: Duration = Duration::from_secs(2);
const ACCEPT_POLL: Duration = Duration::from_millis(50);
/// How often the host's read-only settings are checked for changes.
const SETTINGS_SYNC: Duration = Duration::from_secs(1);

/// The running sandboxes, and whether to notify when their agent exits (a detached run with
/// `--notify`). Added when a start is prepared, removed when its agent's exit is reported or a stop
/// is asked for. Followed, not polled: the daemon exits once it's empty.
pub(super) type RunningSandboxes = Mutex<HashMap<String, RunningSandbox>>;

pub(super) struct RunningSandbox {
    pub(super) notify_on_exit: bool,
    /// `run --rm`: removed when its agent exits by itself.
    pub(super) remove_after_run: bool,
    /// Its published ports; they stop when this entry is removed.
    _port_relays: Vec<PortRelay>,
}

/// Relay `ports` to container `container_id` while the sandbox runs.
fn start_port_relays(ports: &[PortMapping], container_id: &str) -> Result<Vec<PortRelay>> {
    ports.iter().map(|mapping| port_relays::start(*mapping, container_id)).collect()
}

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
    if let Some(pid) = launchd::pid()? {
        println!("daemon already running (pid {pid})");
        return Ok(());
    }
    launchd::register_job()?;
    launchd::kickstart()?;
    println!("daemon started");
    Ok(())
}

/// Stop the running daemon, and its running sandboxes first: they can't work without it
/// (a restarted daemon has a new CA, and no routes or credentials for them).
/// The next command starts the daemon again.
/// A running sandbox refuses it (nothing stopped) unless `force`: it would lose its work in progress.
pub fn stop_daemon(force: bool) -> Result<()> {
    if launchd::pid()?.is_none() {
        println!("daemon isn't running");
        return Ok(());
    }
    let (session, response) = open_session(connect_to_daemon()?, &DaemonRequest::StopAll { force })?;
    close_session(session);
    let DaemonResponse::AllStopped { names } = response else {
        bail!("unexpected response from the daemon");
    };
    for name in names {
        println!("sandbox {name} stopped");
    }
    launchd::kill()?;
    println!("daemon stopped");
    Ok(())
}

/// Tell the daemon, if it runs, to forget sandbox `name` (`DaemonRequest::Forget`); it isn't started
/// for this: not running, it holds nothing of the sandbox.
pub fn forget_sandbox(name: &str) -> Result<()> {
    if launchd::pid()?.is_none() {
        return Ok(());
    }
    let (session, _) =
        open_session(connect_to_daemon()?, &DaemonRequest::Forget { name: name.to_owned() })?;
    close_session(session);
    Ok(())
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
    let egress = Arc::new(Egress::start(SocketAddr::from((any, PROXY_PORT)), host_listeners::ask_to_connect)?);
    // No proxy routes and no Keychain reads here: a sandbox gets its route when it's run.
    setup::refresh_ca_and_helpers(egress.ca_cert_pem(), &HostListeners)?;
    // Once, at start: sandboxes already running (this daemon replaced one) keep it up.
    let mut already_running = HashMap::new();
    for sandbox in sandbox_process::running_sandboxes()? {
        let port_relays = start_port_relays(&sandbox.ports, &sandbox.container_id).unwrap_or_else(|error| {
            eprintln!("ports of {}: {error:#}", sandbox.name);
            Vec::new()
        });
        let entry = RunningSandbox {
            notify_on_exit: false,
            remove_after_run: sandbox.remove_after_run,
            _port_relays: port_relays,
        };
        already_running.insert(sandbox.name, entry);
    }
    let running: Arc<RunningSandboxes> = Arc::new(Mutex::new(already_running));
    host_listeners::start(&egress, &running);
    thread::spawn(|| {
        loop {
            thread::sleep(SETTINGS_SYNC);
            setup::sync_all_settings();
        }
    });

    let open = Arc::new(Mutex::new(0usize));
    let mut idle_since = Instant::now();
    loop {
        match listener.accept() {
            Ok((connection, _)) => start_connection(&egress, &running, &open, connection)?,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL);
                if *open.lock().unwrap() > 0 || !running.lock().unwrap().is_empty() {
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
    egress: &Arc<Egress>,
    running: &Arc<RunningSandboxes>,
    open: &Arc<Mutex<usize>>,
    connection: UnixStream,
) -> Result<()> {
    // Accepted from a non-blocking listener: macOS hands it over non-blocking too.
    connection.set_nonblocking(false)?;
    *open.lock().unwrap() += 1;
    let (egress, running, open) = (egress.clone(), running.clone(), open.clone());
    thread::spawn(move || {
        if let Err(error) = serve_connection(&egress, &running, connection) {
            eprintln!("request failed: {error:#}");
        }
        *open.lock().unwrap() -= 1;
    });
    Ok(())
}

/// One request, its response, then wait until the CLI closes the connection.
fn serve_connection(egress: &Egress, running: &RunningSandboxes, connection: UnixStream) -> Result<()> {
    let mut reader = BufReader::new(connection.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let response = match handle_request(egress, running, serde_json::from_str(&line)?) {
        Ok(response) => response,
        Err(error) => DaemonResponse::Error(format!("{error:#}")),
    };
    writeln!(&connection, "{}", serde_json::to_string(&response)?)?;
    // Blocks until the CLI is done (or killed).
    let _ = reader.read_line(&mut line);
    Ok(())
}

fn handle_request(
    egress: &Egress,
    running: &RunningSandboxes,
    request: DaemonRequest,
) -> Result<DaemonResponse> {
    Ok(match request {
        DaemonRequest::PrepareRun {
            name,
            agent,
            api_key,
            detach_task,
            notify_on_exit,
            ports,
            volumes,
            network,
            remove_after_run,
            workspace,
            read_only,
            config_home,
        } => {
            let workspace = Workspace { path: workspace, read_only, config_home };
            // A fresh provider each run: this run's API key, or the OAuth one from Keychain.
            let provider = agent::get(&agent, api_key.as_deref())
                .with_context(|| format!("unsupported agent: {agent}"))?;
            let prepared = setup::prepare(
                name,
                &agent,
                provider.as_ref(),
                detach_task.as_deref(),
                &ports,
                &volumes,
                &network,
                remove_after_run,
                &workspace,
                egress.ca_cert_pem(),
                &HostListeners,
            )?;
            // Its proxy route, with this run's credential.
            egress.remove(&prepared.name);
            egress.add(&prepared.name, prepared.subnet, vec![provider], prepared.network)?;
            // A running one is still running its earlier start: this prepared none.
            if !prepared.running {
                let port_relays = start_port_relays(&prepared.ports, &prepared.container_id)?;
                let entry = RunningSandbox {
                    notify_on_exit: detach_task.is_some() && notify_on_exit,
                    remove_after_run: prepared.remove_after_run,
                    _port_relays: port_relays,
                };
                running.lock().unwrap().insert(prepared.name.clone(), entry);
            }
            DaemonResponse::RunPrepared {
                name: prepared.name,
                container_id: prepared.container_id,
                running: prepared.running,
            }
        }
        DaemonRequest::StopAll { force } => {
            let sandboxes = sandbox_process::running_sandboxes()?;
            if !force && !sandboxes.is_empty() {
                let names: Vec<&str> = sandboxes.iter().map(|sandbox| sandbox.name.as_str()).collect();
                bail!(
                    "running: {}. Nothing stopped; --force stops them, losing their work in progress",
                    names.join(", ")
                );
            }
            let mut names = Vec::new();
            for sandbox in sandboxes {
                forget(egress, running, &sandbox.name);
                if sandbox_process::stop_container_of(&sandbox.name)? {
                    names.push(sandbox.name);
                }
            }
            DaemonResponse::AllStopped { names }
        }
        DaemonRequest::Update { name, read_only, volumes, ports, network } => {
            let changes = SettingsUpdate { read_only, volumes, ports, network };
            let container_rebuilt = setup::update(&name, changes, egress.ca_cert_pem(), &HostListeners)?;
            DaemonResponse::Updated { container_rebuilt }
        }
        DaemonRequest::Forget { name } => {
            forget(egress, running, &name);
            DaemonResponse::Done
        }
    })
}

/// Drop what this daemon holds of sandbox `name`: its proxy route and running entry (so its
/// agent's exit, if reported while it's stopped, doesn't notify).
fn forget(egress: &Egress, running: &RunningSandboxes, name: &str) {
    running.lock().unwrap().remove(name);
    egress.remove(name);
}
