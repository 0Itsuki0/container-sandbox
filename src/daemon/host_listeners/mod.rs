//! What sandboxes ask of the Mac, each on its own listener on every sandbox network's gateway,
//! answering registered sandboxes only. Each feature also owns its side in the container: the
//! helpers in the sandbox's `bin` dir, and how the agent finds them.
//!
//! - `open_url`: opening a URL in the Mac's browser (and a login's callback)
//! - `clipboard`: the Mac's clipboard (images in, text out)
//! - `file_requests`: files from the Mac a prompt names
//! - `http`: the minimal HTTP they all speak

mod clipboard;
mod file_requests;
mod http;
mod open_url;

use std::fs::Permissions;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use anyhow::Result;

use crate::egress::Egress;

/// Start every listener, each on its own thread, on all interfaces: the sandbox networks' gateways.
pub(super) fn start(egress: &Arc<Egress>) {
    let any = Ipv4Addr::UNSPECIFIED;
    let listeners: [(u16, fn(SocketAddr, &Egress)); 3] = [
        (open_url::PORT, open_url::serve),
        (clipboard::PORT, clipboard::serve),
        (file_requests::PORT, file_requests::serve),
    ];
    for (port, serve) in listeners {
        let egress = egress.clone();
        thread::spawn(move || serve(SocketAddr::from((any, port)), &egress));
    }
}

/// Write every feature's helpers into a sandbox's `bin` dir, `bin` on the host.
pub(super) fn write_helpers(bin: &Path) -> Result<()> {
    open_url::write_helpers(bin)?;
    clipboard::write_helpers(bin)?;
    file_requests::write_helpers(bin)
}

/// The container's environment, set at `container create`. `bin_in_container`: the `bin` dir there.
pub(super) fn container_env(gateway: Ipv4Addr, bin_in_container: &str) -> Vec<String> {
    open_url::container_env(gateway, bin_in_container)
}

/// `start.sh` lines, run before the agent at every start.
pub(super) fn start_script_lines(gateway: Ipv4Addr, bin_in_container: &str) -> String {
    clipboard::start_script_lines(gateway) + &file_requests::start_script_lines(gateway, bin_in_container)
}

fn write_executable(path: &Path, content: &str) -> Result<()> {
    std::fs::write(path, content)?;
    std::fs::set_permissions(path, Permissions::from_mode(0o755))?;
    Ok(())
}
