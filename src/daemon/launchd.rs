//! The daemon's launchd job: the CLI registers it, launchd owns its socket and starts the daemon on
//! the first connection; the daemon takes the socket from launchd.

use std::ffi::{CString, c_char, c_int, c_void};
use std::io;
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use crate::paths;

/// The job's label; also the binary's signing identifier.
const LABEL: &str = "itsuki.enjoy.container-sandbox";
/// The socket's name in the job's plist.
const SOCKET: &str = "Listeners";
/// How long a fresh job may take to create its socket.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

unsafe extern "C" {
    /// POSIX `getuid(2)`: the launchd domain is per user.
    fn getuid() -> u32;
    /// `<launch.h>`: the sockets launchd opened for this job, by their name in the plist.
    fn launch_activate_socket(name: *const c_char, fds: *mut *mut c_int, count: *mut usize) -> c_int;
    fn free(pointer: *mut c_void);
}

/// Start the daemon now, even with no connection.
pub(super) fn kickstart() -> Result<()> {
    launchctl(&["kickstart", &target()])?;
    Ok(())
}

/// Stop the running daemon.
pub(super) fn kill() -> Result<()> {
    launchctl(&["kill", "SIGTERM", &target()])?;
    Ok(())
}

/// The running daemon's pid; `None` when it isn't running.
pub(super) fn pid() -> Result<Option<u32>> {
    // Fails when the job isn't registered: not running either.
    let Ok(job) = launchctl(&["print", &target()]) else {
        return Ok(None);
    };
    Ok(job.lines().find_map(|line| line.trim().strip_prefix("pid = ")?.parse().ok()))
}

/// Write the plist and bootstrap the job, unless it's already registered as this binary with its
/// socket in place. Returns once the socket exists.
pub(super) fn register_job() -> Result<()> {
    let plist_path = plist_path()?;
    let plist = plist()?;
    let socket = paths::daemon_socket()?;
    let target = target();
    let registered = launchctl(&["print", &target]).is_ok();
    if registered
        && std::fs::read_to_string(&plist_path).is_ok_and(|current| current == plist)
        && socket.exists()
    {
        return Ok(());
    }
    if registered {
        // Another binary (another build path): replace it, or its daemon would answer this CLI.
        // Or its socket is gone (e.g. the app dir deleted): launchd creates it only when loading the job.
        launchctl(&["bootout", &target])?;
    }
    std::fs::create_dir_all(paths::app_dir()?)?;
    if let Some(dir) = plist_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&plist_path, plist)?;
    // Left by a daemon from before launchd owned it: launchd creates the socket itself.
    let _ = std::fs::remove_file(&socket);
    let domain = format!("gui/{}", unsafe { getuid() });
    launchctl(&["bootstrap", &domain, &plist_path.display().to_string()])?;
    // Not there yet when `bootstrap` returns (tested: the first connection failed).
    let started = Instant::now();
    while !socket.exists() {
        ensure!(started.elapsed() < SOCKET_TIMEOUT, "launchd didn't create {}", socket.display());
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// `~/Library/LaunchAgents/<label>.plist`.
fn plist_path() -> Result<PathBuf> {
    let home = std::env::home_dir().context("could not determine the home directory")?;
    Ok(home.join(format!("Library/LaunchAgents/{LABEL}.plist")))
}

/// The job in this user's launchd domain.
fn target() -> String {
    format!("gui/{}/{LABEL}", unsafe { getuid() })
}

/// On demand only (no `RunAtLoad` / `KeepAlive`): launchd starts it when `daemon.sock` is connected to.
fn plist() -> Result<String> {
    let program = xml_escape(&std::env::current_exe()?.display().to_string());
    let socket = xml_escape(&paths::daemon_socket()?.display().to_string());
    let log = xml_escape(&paths::daemon_log()?.display().to_string());
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{program}</string>
        <string>daemon</string>
        <string>run</string>
    </array>
    <key>Sockets</key>
    <dict>
        <key>{SOCKET}</key>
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

/// The listening socket launchd opened for this job (plist `Sockets` → `SOCKET`).
pub(super) fn listener() -> Result<UnixListener> {
    let name = CString::new(SOCKET)?;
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

/// Run `launchctl args…`, returning its stdout; failing on a non-zero exit.
fn launchctl(args: &[&str]) -> Result<String> {
    let output = Command::new("launchctl").args(args).stdin(Stdio::null()).output()?;
    ensure!(
        output.status.success(),
        "`launchctl {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
