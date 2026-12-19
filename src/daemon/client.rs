//! The CLI side: connect to the daemon, one session per command.

use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};

use super::{Reply, Request};
use crate::paths;

/// One CLI command's connection to the daemon, until `close_session`.
pub struct Session {
    connection: UnixStream,
}

/// Send `request` over `connection`; returns the session and the daemon's reply.
pub fn open_session(mut connection: UnixStream, request: &Request) -> Result<(Session, Reply)> {
    writeln!(connection, "{}", serde_json::to_string(request)?)?;
    let mut line = String::new();
    BufReader::new(&connection).read_line(&mut line)?;
    match serde_json::from_str(&line).context("no reply from the daemon")? {
        Reply::Error(error) => Err(anyhow!(error)),
        reply => Ok((Session { connection }, reply)),
    }
}

/// End the session. If the CLI is killed instead, the OS closes the connection.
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
