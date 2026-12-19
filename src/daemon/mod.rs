//! The daemon: one per machine, like sbx's `sandboxd`. Owns the proxy, open-url, the networks
//! and the registry. A CLI opens a session for its sandbox over a Unix socket, and keeps that
//! connection open for the sandbox's lifetime: when it closes, the daemon tears the sandbox down.
//! With no session left for `IDLE_EXIT`, the daemon exits.

mod client;
mod open_url;
mod sandbox;

use std::fs::{File, Permissions};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::egress::Egress;
use crate::paths;
use crate::registry;
use sandbox::{setup_sandbox, teardown_sandbox};

pub use client::{Session, close_session, connect_or_start_daemon, open_session};

/// The proxy, on every sandbox network's gateway.
pub const PROXY_PORT: u16 = 3128;
/// The open-url listener, next to the proxy.
pub const OPEN_URL_PORT: u16 = 3129;
/// Where `paths::mount_dir()` appears in the container.
pub const CONTAINER_MOUNT_DIR: &str = "/mnt/container-sandbox";

#[derive(Serialize, Deserialize)]
struct SessionRequest {
    id: String,
    agent: String,
    api_key: Option<String>,
}

/// What the CLI needs to run the sandbox's container.
#[derive(Serialize, Deserialize)]
pub struct ContainerConfig {
    pub network: String,
    pub gateway: Ipv4Addr,
    pub image: String,
    pub startup_script: String,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Ready(ContainerConfig),
    Error(String),
}

/// Asks the host to open one http(s) URL. Installed as `xdg-open` and set as `BROWSER`.
const OPEN_URL_HELPER: &str = r#"#!/bin/sh
[ "$#" -eq 1 ] || { echo "usage: xdg-open URL" >&2; exit 2; }
curl -sf --noproxy '*' -m 5 --data-binary "$1" "$CONTAINER_SANDBOX_OPEN_URL" >/dev/null && exit 0
echo "Open this URL: $1" >&2
exit 1
"#;

/// How long the daemon stays with no session before exiting: lets a relaunch reuse it,
/// and ends a daemon that started but never got a session.
const IDLE_EXIT: Duration = Duration::from_secs(2);
const ACCEPT_POLL: Duration = Duration::from_millis(50);

struct Sessions {
    open: usize,
    idle_since: Instant,
}

/// Run the daemon until it has had no session for `IDLE_EXIT`.
pub fn run() -> Result<()> {
    std::fs::create_dir_all(paths::app_dir()?)?;
    let lock = File::create(paths::daemon_lock()?)?;
    // Blocks while another daemon runs or is exiting; then this one takes over.
    lock.lock()?;

    // Left by a daemon that died: their containers trust a CA that no longer exists.
    for sandbox in registry::list()? {
        teardown_sandbox(None, &sandbox.id);
    }

    let any = Ipv4Addr::UNSPECIFIED;
    let egress = Arc::new(Egress::start(SocketAddr::from((any, PROXY_PORT)))?);
    write_mount_dir(&egress)?;
    {
        let egress = egress.clone();
        thread::spawn(move || open_url::serve(SocketAddr::from((any, OPEN_URL_PORT)), &egress));
    }

    let sessions = Arc::new(Mutex::new(Sessions {
        open: 0,
        idle_since: Instant::now(),
    }));
    let socket = paths::daemon_socket()?;
    // Stale from a dead daemon; safe to remove while holding the lock.
    let _ = std::fs::remove_file(&socket);
    let mut listener = bind_socket(&socket)?;
    loop {
        match listener.accept() {
            Ok((connection, _)) => start_session(&egress, &sessions, connection)?,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let idle = {
                    let sessions = sessions.lock().unwrap();
                    sessions.open == 0 && sessions.idle_since.elapsed() >= IDLE_EXIT
                };
                if !idle {
                    thread::sleep(ACCEPT_POLL);
                    continue;
                }
                // No new CLI can reach this daemon now; one that tries starts a new daemon,
                // which waits for this one's lock.
                let _ = std::fs::remove_file(&socket);
                // Connected before the removal: still this daemon's to serve.
                let mut served = false;
                while let Ok((connection, _)) = listener.accept() {
                    start_session(&egress, &sessions, connection)?;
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

/// Serve `connection` on its own thread, counted in `sessions` while it lasts.
fn start_session(
    egress: &Arc<Egress>,
    sessions: &Arc<Mutex<Sessions>>,
    connection: UnixStream,
) -> Result<()> {
    // Accepted from a non-blocking listener: macOS hands it over non-blocking too.
    connection.set_nonblocking(false)?;
    sessions.lock().unwrap().open += 1;
    let (egress, sessions) = (egress.clone(), sessions.clone());
    thread::spawn(move || {
        if let Err(error) = serve_session(&egress, connection) {
            eprintln!("sandbox session failed: {error:#}");
        }
        let mut sessions = sessions.lock().unwrap();
        sessions.open -= 1;
        if sessions.open == 0 {
            sessions.idle_since = Instant::now();
        }
    });
    Ok(())
}

/// The CA and the open-url helper, mounted into every container.
fn write_mount_dir(egress: &Egress) -> Result<()> {
    let mount = paths::mount_dir()?;
    std::fs::create_dir_all(mount.join("bin"))?;
    std::fs::write(mount.join("ca.pem"), egress.ca_cert_pem())?;
    let helper = mount.join("bin/xdg-open");
    std::fs::write(&helper, OPEN_URL_HELPER)?;
    std::fs::set_permissions(helper, Permissions::from_mode(0o755))?;
    Ok(())
}

/// One CLI session: set up its sandbox, then tear it down when the CLI's connection closes.
fn serve_session(egress: &Egress, connection: UnixStream) -> Result<()> {
    let mut reader = BufReader::new(connection.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let request: SessionRequest = serde_json::from_str(&line)?;

    let reply = match setup_sandbox(egress, &request) {
        Ok(container) => Reply::Ready(container),
        Err(error) => Reply::Error(format!("{error:#}")),
    };
    let ready = matches!(reply, Reply::Ready(_));
    writeln!(&connection, "{}", serde_json::to_string(&reply)?)?;
    if ready {
        // Blocks until the CLI exits or is killed.
        let _ = reader.read_line(&mut line);
    }
    teardown_sandbox(Some(egress), &request.id);
    Ok(())
}
