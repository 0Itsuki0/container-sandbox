//! What sandboxes ask of the Mac, each on its own listener on every sandbox network's gateway,
//! answering registered sandboxes only. Each feature also owns its side in the container: the
//! helpers in the sandbox's `bin` dir, and how the agent finds them.
//!
//! - `open_url`: opening a URL in the Mac's browser (and a login's callback)
//! - `clipboard`: the Mac's clipboard (images in, text out)
//! - `file_requests`: files from the Mac a prompt names
//! - `agent_exits`: the agent's exit, reported by `start.sh`
//! - `http`: the minimal HTTP they all speak
//!
//! And the dialog the egress proxy asks for a network policy's `ask` (`ask_to_connect`).

mod agent_exits;
mod clipboard;
mod file_requests;
mod http;
mod open_url;

use std::fs::Permissions;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::daemon_process::RunningSandboxes;
use super::egress_proxy::EgressProxy;
use crate::sandbox::setup::HostServices;

/// Start every listener, each on its own thread, on all interfaces: the sandbox networks' gateways.
/// `running`: followed by the agent-exit listener.
pub(super) fn start(egress_proxy: &Arc<EgressProxy>, running: &Arc<RunningSandboxes>) {
    let any = Ipv4Addr::UNSPECIFIED;
    let listeners: [(u16, fn(SocketAddr, &EgressProxy)); 3] = [
        (open_url::PORT, open_url::serve),
        (clipboard::PORT, clipboard::serve),
        (file_requests::PORT, file_requests::serve),
    ];
    for (port, serve) in listeners {
        let egress_proxy = egress_proxy.clone();
        thread::spawn(move || serve(SocketAddr::from((any, port)), &egress_proxy));
    }
    let (egress_proxy, running) = (egress_proxy.clone(), running.clone());
    thread::spawn(move || agent_exits::serve(SocketAddr::from((any, agent_exits::PORT)), &egress_proxy, &running));
}

/// The listeners' side in every sandbox, for `sandbox::setup`.
pub(crate) struct HostListeners;

impl HostServices for HostListeners {
    fn write_helpers(&self, bin: &Path) -> Result<()> {
        open_url::write_helpers(bin)?;
        clipboard::write_helpers(bin)?;
        file_requests::write_helpers(bin)
    }

    fn container_env(&self, gateway: Ipv4Addr, bin_in_container: &str) -> Vec<String> {
        open_url::container_env(gateway, bin_in_container)
    }

    fn start_script_lines(&self, gateway: Ipv4Addr, bin_in_container: &str) -> String {
        clipboard::start_script_lines(gateway)
            + &file_requests::start_script_lines(gateway, bin_in_container)
            + &agent_exits::start_script_lines(gateway)
    }

    fn run_agent_lines(&self, agent_script: &str) -> String {
        agent_exits::run_agent_lines(agent_script)
    }
}

/// A dialog closes as Deny if left unanswered.
const DIALOG_TIMEOUT_SECONDS: u32 = 60;

/// One connect dialog at a time: a sandbox opening many connections queues them, not a stack of
/// dialogs.
static CONNECT_DIALOG_LOCK: Mutex<()> = Mutex::new(());

/// Whether sandbox `sandbox_name` may connect to `host`: asked on the Mac, for this connection only
/// (the proxy's `AskToConnect`). A dialog that fails to show: denied.
pub(super) fn ask_to_connect(sandbox_name: &str, host: &str) -> bool {
    let _one_at_a_time = CONNECT_DIALOG_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let message = format!("Sandbox {sandbox_name} wants to connect to {host}.\n\nAllow this connection?");
    ask_allow_or_deny(&message).unwrap_or_else(|error| {
        eprintln!("connect dialog for {sandbox_name} failed: {error}");
        false
    })
}

/// Ask `message` on the Mac, Allow or Deny. Unanswered within `DIALOG_TIMEOUT_SECONDS`: denied.
fn ask_allow_or_deny(message: &str) -> io::Result<bool> {
    let script = format!(
        "display dialog {} with title \"container-sandbox\" buttons {{\"Deny\", \"Allow\"}} \
         default button \"Deny\" cancel button \"Deny\" giving up after {DIALOG_TIMEOUT_SECONDS}",
        quote_for_applescript(message)
    );
    let output = run_applescript(&script)?;
    let dialog_result = String::from_utf8_lossy(&output.stdout);
    Ok(dialog_result.contains("button returned:Allow") && !dialog_result.contains("gave up:true"))
}

/// Run AppleScript `script` (`osascript -e`), its output captured.
fn run_applescript(script: &str) -> io::Result<Output> {
    applescript_command(script).output()
}

/// Like `run_applescript`, for a dialog that can't close itself: killed after
/// `DIALOG_TIMEOUT_SECONDS`, `None` then.
fn run_applescript_dialog(script: &str) -> io::Result<Option<Output>> {
    let mut child = applescript_command(script).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let deadline = Instant::now() + Duration::from_secs(DIALOG_TIMEOUT_SECONDS.into());
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(100));
    }
    child.wait_with_output().map(Some)
}

fn applescript_command(script: &str) -> Command {
    let mut command = Command::new("/usr/bin/osascript");
    command.args(["-e", script]).stdin(Stdio::null());
    command
}

/// `text` as an AppleScript string literal.
fn quote_for_applescript(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn write_executable(path: &Path, content: &str) -> Result<()> {
    std::fs::write(path, content)?;
    std::fs::set_permissions(path, Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_for_applescript() {
        assert_eq!(quote_for_applescript(r#"a "b" \c"#), r#""a \"b\" \\c""#);
    }
}
