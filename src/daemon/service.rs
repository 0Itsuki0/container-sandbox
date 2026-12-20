//! The daemon process: serves CLI connections, runs the proxy and open-url, keeps settings synced.
//! Exits once no connection is open and no sandbox container runs, for `IDLE_EXIT`.

use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::sandbox::{Sandboxes, Workspace};
use super::{
    CLIPBOARD_PORT, DaemonReply, DaemonRequest, HOST_PATHS_PORT, OPEN_URL_PORT, PROXY_PORT, clipboard,
    host_paths, launchd, open_url,
};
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

/// Run the daemon until it's idle for `IDLE_EXIT`. Started by launchd, which owns its socket and
/// runs one instance at a time.
pub fn run() -> Result<()> {
    std::fs::create_dir_all(paths::app_dir()?)?;
    let listener = launchd::listener()?;
    listener.set_nonblocking(true)?;

    let any = Ipv4Addr::UNSPECIFIED;
    let egress = Arc::new(Egress::start(SocketAddr::from((any, PROXY_PORT)))?);
    let sandboxes = Arc::new(Sandboxes::load(egress.clone())?);
    {
        let egress = egress.clone();
        thread::spawn(move || open_url::serve(SocketAddr::from((any, OPEN_URL_PORT)), &egress));
    }
    {
        let egress = egress.clone();
        thread::spawn(move || clipboard::serve(SocketAddr::from((any, CLIPBOARD_PORT)), &egress));
    }
    {
        let egress = egress.clone();
        thread::spawn(move || host_paths::serve(SocketAddr::from((any, HOST_PATHS_PORT)), &egress));
    }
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

/// One request, its reply, then wait until the CLI closes the connection.
fn serve_connection(sandboxes: &Sandboxes, connection: UnixStream) -> Result<()> {
    let mut reader = BufReader::new(connection.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let reply = match handle_request(sandboxes, serde_json::from_str(&line)?) {
        Ok(reply) => reply,
        Err(error) => DaemonReply::Error(format!("{error:#}")),
    };
    writeln!(&connection, "{}", serde_json::to_string(&reply)?)?;
    // Blocks until the CLI is done (or killed).
    let _ = reader.read_line(&mut line);
    Ok(())
}

fn handle_request(sandboxes: &Sandboxes, request: DaemonRequest) -> Result<DaemonReply> {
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
            DaemonReply::RunPrepared { id, running }
        }
        DaemonRequest::Stop { id } => {
            sandboxes.stop(&id)?;
            DaemonReply::Done
        }
        DaemonRequest::StopAll { force } => {
            sandboxes.stop_all(force)?;
            DaemonReply::Done
        }
        DaemonRequest::Rm { id } => {
            sandboxes.rm(&id)?;
            DaemonReply::Done
        }
        DaemonRequest::Prune => {
            sandboxes.prune()?;
            DaemonReply::Done
        }
        DaemonRequest::List => DaemonReply::Sandboxes(sandboxes.ls()?),
    })
}
