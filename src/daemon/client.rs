//! The CLI side: connect to the daemon, one session per command; start, stop, status.

use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};

use super::{Reply, Request, launchd};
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
/// A sandbox running a detached task refuses it (nothing stopped) unless `force`: it would lose the task.
pub fn stop_daemon(force: bool) -> Result<()> {
    if launchd::status()?.pid.is_none() {
        return Ok(());
    }
    let (session, _) = open_session(connect_to_daemon()?, &Request::StopAll { force })?;
    close_session(session);
    launchd::kill()
}

pub struct DaemonStatus {
    /// Its job is set up.
    pub registered: bool,
    /// Running, as this process.
    pub pid: Option<u32>,
    pub socket: PathBuf,
    pub log: PathBuf,
}

pub fn daemon_status() -> Result<DaemonStatus> {
    let job = launchd::status()?;
    Ok(DaemonStatus {
        registered: job.registered,
        pid: job.pid,
        socket: paths::daemon_socket()?,
        log: paths::daemon_log()?,
    })
}

/// The daemon's log.
pub fn log_path() -> Result<PathBuf> {
    paths::daemon_log()
}
