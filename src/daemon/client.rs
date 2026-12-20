//! The CLI side: register the daemon's launchd job, connect, one session per command.

use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, ensure};

use super::{LAUNCHD_LABEL, LAUNCHD_SOCKET, Reply, Request};
use crate::paths;

unsafe extern "C" {
    /// POSIX `getuid(2)`: the launchd domain is per user.
    fn getuid() -> u32;
}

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

/// Connect to the daemon. launchd owns its socket and starts it on the first connection;
/// the job is registered here first if it isn't, or if it points at another binary.
pub fn connect_to_daemon() -> Result<UnixStream> {
    register_launchd_job()?;
    let socket = paths::daemon_socket()?;
    UnixStream::connect(&socket).with_context(|| format!("connecting to {}", socket.display()))
}

/// Start the daemon now, setting its job up first if needed.
pub fn start_daemon() -> Result<()> {
    register_launchd_job()?;
    launchctl(&["kickstart", &launchd_target()])
}

/// Stop the running daemon, and its running sandboxes first: they can't work without it
/// (a restarted daemon has a new CA, and no routes or credentials for them).
/// The next command starts the daemon again.
/// A sandbox running a detached task refuses it (nothing stopped) unless `force`: it would lose the task.
pub fn stop_daemon(force: bool) -> Result<()> {
    if daemon_status()?.pid.is_none() {
        return Ok(());
    }
    let (session, _) = open_session(connect_to_daemon()?, &Request::StopAll { force })?;
    close_session(session);
    launchctl(&["kill", "SIGTERM", &launchd_target()])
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
    let output = Command::new("launchctl")
        .args(["print", &launchd_target()])
        .stdin(Stdio::null())
        .output()?;
    let registered = output.status.success();
    let pid = String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.trim().strip_prefix("pid = ")?.parse().ok());
    Ok(DaemonStatus {
        registered,
        pid,
        socket: paths::daemon_socket()?,
        log: paths::daemon_log()?,
    })
}

/// The daemon's job in this user's launchd domain.
fn launchd_target() -> String {
    format!("gui/{}/{LAUNCHD_LABEL}", unsafe { getuid() })
}

/// Write the plist and bootstrap the job, unless it's already registered as this binary.
fn register_launchd_job() -> Result<()> {
    let plist_path = paths::launch_agent_plist()?;
    let plist = launchd_plist()?;
    let target = launchd_target();
    let registered = launchctl(&["print", &target]).is_ok();
    if registered && std::fs::read_to_string(&plist_path).is_ok_and(|current| current == plist) {
        return Ok(());
    }
    if registered {
        // Another binary (another build path): replace it, or its daemon would answer this CLI.
        launchctl(&["bootout", &target])?;
    }
    std::fs::create_dir_all(paths::app_dir()?)?;
    if let Some(dir) = plist_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&plist_path, plist)?;
    // Left by a daemon from before launchd owned it: launchd creates the socket itself.
    let _ = std::fs::remove_file(paths::daemon_socket()?);
    let domain = format!("gui/{}", unsafe { getuid() });
    launchctl(&["bootstrap", &domain, &plist_path.display().to_string()])
}

/// On demand only (no `RunAtLoad` / `KeepAlive`): launchd starts it when `daemon.sock` is connected to.
fn launchd_plist() -> Result<String> {
    let program = xml_escape(&std::env::current_exe()?.display().to_string());
    let socket = xml_escape(&paths::daemon_socket()?.display().to_string());
    let log = xml_escape(&paths::daemon_log()?.display().to_string());
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LAUNCHD_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{program}</string>
        <string>daemon</string>
        <string>run</string>
    </array>
    <key>Sockets</key>
    <dict>
        <key>{LAUNCHD_SOCKET}</key>
        <dict>
            <key>SockPathName</key>
            <string>{socket}</string>
            <key>SockPathMode</key>
            <integer>384</integer>
        </dict>
    </dict>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
    </dict>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    ))
}

fn launchctl(args: &[&str]) -> Result<()> {
    let output = Command::new("launchctl").args(args).stdin(Stdio::null()).output()?;
    ensure!(
        output.status.success(),
        "`launchctl {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
