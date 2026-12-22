//! The agent's exit, reported by `start.sh`: it runs the agent as its child, then sends the exit
//! code here. Any agent, attached or detached. The daemon's running sandboxes follow it (it exits
//! once none runs), and a detached run started with `--notify` shows a notification.

use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::thread;

use super::http::{read_request, respond};
use super::{quote_for_applescript, run_applescript};
use crate::daemon::daemon_process::RunningSandboxes;
use crate::daemon::egress_proxy::EgressProxy;
use crate::sandbox::sandbox_process;
use crate::shell::quote;

/// The listener's port.
pub(super) const PORT: u16 = 3132;
/// The whole request, headers included: an exit code as text in the body.
const MAX_REQUEST_BYTES: usize = 4 * 1024;

pub(super) fn serve(bind: SocketAddr, egress_proxy: &EgressProxy, running: &RunningSandboxes) {
    let listener = match TcpListener::bind(bind) {
        Ok(listener) => listener,
        Err(error) => return eprintln!("agent exits: cannot listen on {bind}: {error}"),
    };
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let Some(sandbox_name) = stream.peer_addr().ok().and_then(|peer| egress_proxy.sandbox_of(peer.ip()))
        else {
            continue;
        };
        let code = read_request(&mut stream, MAX_REQUEST_BYTES)
            .ok()
            .and_then(|request| String::from_utf8(request.body).ok()?.trim().parse::<i32>().ok());
        respond(&mut stream, "200 OK", "text/plain", b"");
        // No longer running; notify or remove only if asked (a stop asked for removed it first).
        let Some(ended) = running.lock().unwrap().remove(&sandbox_name) else { continue };
        if ended.notify_on_exit {
            notify(&sandbox_name, code);
        }
        if ended.remove_after_run {
            // Its own thread: `rm` stops the container, which is exiting, and waits for that.
            thread::spawn(move || {
                if let Err(error) = sandbox_process::rm(&[sandbox_name.clone()], true) {
                    eprintln!("removing {sandbox_name} after its run (--rm) failed: {error:#}");
                }
            });
        }
    }
}

/// Lines telling `start.sh` where to report.
pub(super) fn start_script_lines(gateway: Ipv4Addr) -> String {
    format!("export CONTAINER_SANDBOX_AGENT_EXIT=http://{gateway}:{PORT}\n")
}

/// The end of `start.sh`: run `agent_script` as a child, not `exec`, so its exit can be reported.
/// - stdin: saved on fd 3 first; a background command's stdin is otherwise `/dev/null`, and an
///   attached agent needs the terminal (tested)
/// - `container stop` signals this shell (the container's main process): passed on to the agent
///   (tested: stopped in 1s, exit code reported)
/// - Ctrl+C reaches the agent from the terminal directly; this shell ignores it
pub(super) fn run_agent_lines(agent_script: &str) -> String {
    format!(
        "exec 3<&0\n\
         sh {agent_script} <&3 3<&- &\n\
         agent=$!\n\
         exec 3<&-\n\
         trap 'kill -TERM \"$agent\" 2>/dev/null' TERM\n\
         while :; do wait \"$agent\"; code=$?; kill -0 \"$agent\" 2>/dev/null || break; done\n\
         curl -s --noproxy '*' -m 5 --data-binary \"$code\" \"$CONTAINER_SANDBOX_AGENT_EXIT\" >/dev/null 2>&1\n\
         exit \"$code\"\n",
        agent_script = quote(agent_script),
    )
}

/// A macOS notification: the detached task in `sandbox_name` ended, with `code`.
fn notify(sandbox_name: &str, code: Option<i32>) {
    let message = match code {
        Some(0) => format!("Sandbox {sandbox_name}: task finished"),
        Some(code) => format!("Sandbox {sandbox_name}: task failed (exit {code})"),
        None => format!("Sandbox {sandbox_name}: task ended"),
    };
    let script = format!(
        "display notification {} with title \"container-sandbox\"",
        quote_for_applescript(&message)
    );
    match run_applescript(&script) {
        Ok(output) if output.status.success() => {}
        Ok(output) => eprintln!(
            "notification for {sandbox_name} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(error) => eprintln!("notification for {sandbox_name} failed: {error}"),
    }
}
