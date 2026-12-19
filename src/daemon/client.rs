//! The CLI side: connect to the daemon and open a session for one sandbox.

use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};

use super::{ContainerConfig, Reply, SessionRequest};
use crate::paths;

/// A sandbox the daemon is running, until `close_session`.
pub struct Session {
    pub container: ContainerConfig,
    connection: UnixStream,
}

/// Ask the daemon, over `connection`, to set up sandbox `id` running `agent`.
pub fn open_session(
    mut connection: UnixStream,
    id: &str,
    agent: &str,
    api_key: Option<&str>,
) -> Result<Session> {
    let request = SessionRequest {
        id: id.to_owned(),
        agent: agent.to_owned(),
        api_key: api_key.map(String::from),
    };
    writeln!(connection, "{}", serde_json::to_string(&request)?)?;

    let mut line = String::new();
    BufReader::new(&connection).read_line(&mut line)?;
    match serde_json::from_str(&line).context("no reply from the daemon")? {
        Reply::Ready(container) => Ok(Session {
            container,
            connection,
        }),
        Reply::Error(error) => Err(anyhow!(error)),
    }
}

/// End the session: the daemon tears the sandbox down.
/// If the CLI is killed instead, the OS closes the connection, with the same effect.
pub fn close_session(session: Session) {
    let _ = session.connection.shutdown(Shutdown::Both);
}

/// Connect to the running daemon, or start one and connect.
pub fn connect_or_start_daemon() -> Result<UnixStream> {
    let socket = paths::daemon_socket()?;
    if let Ok(connection) = UnixStream::connect(&socket) {
        return Ok(connection);
    }
    std::fs::create_dir_all(paths::app_dir()?)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths::daemon_log()?)?;
    Command::new(std::env::current_exe()?)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Its own process group: Ctrl-C in this terminal must not reach it.
        .process_group(0)
        .spawn()
        .context("failed to start the daemon")?;
    for _ in 0..50 {
        thread::sleep(Duration::from_millis(100));
        if let Ok(connection) = UnixStream::connect(&socket) {
            return Ok(connection);
        }
    }
    Err(anyhow!("the daemon did not start; see {}", paths::daemon_log()?.display()))
}
