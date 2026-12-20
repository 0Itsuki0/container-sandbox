//! Files from the Mac named in a sandbox prompt: a path dropped into the terminal only types the path,
//! which doesn't exist in the container. The agent's prompt hook (`file_request_hook.py`) finds the
//! absolute paths in the prompt, keeps those missing in the container (only it knows what it has:
//! copied earlier, its own files such as `/usr/bin/env`) and posts them here, one per line. The ones
//! on the Mac, outside the workspace, are asked for in a dialog; if allowed, they go back as a tar
//! archive, unpacked at the same paths in the container.
//!
//! Anything in the container can call this, not only the hook: an unexpected dialog is the defence.

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};

use super::http::{read_request, respond};
use super::write_executable;
use crate::egress::Egress;
use crate::registry;

/// The listener's port.
pub(super) const PORT: u16 = 3131;
/// The agent's prompt hook: files the prompt names on the Mac, copied into the container.
const HOOK: &str = include_str!("file_request_hook.py");
/// In the sandbox's `bin` dir: `HOOK`.
const HOOK_FILE: &str = "file-request-hook.py";

pub(super) fn write_helpers(bin: &Path) -> Result<()> {
    write_executable(&bin.join(HOOK_FILE), HOOK)
}

/// Lines telling the agent's prompt hook where it is and where to ask.
pub(super) fn start_script_lines(gateway: Ipv4Addr, bin_in_container: &str) -> String {
    format!(
        "export CONTAINER_SANDBOX_FILE_REQUESTS=http://{gateway}:{PORT}\n\
         export CONTAINER_SANDBOX_FILE_REQUEST_HOOK={bin_in_container}/{HOOK_FILE}\n"
    )
}

/// The paths the hook sends.
const MAX_REQUEST_BYTES: usize = 4 << 20;
/// Larger copies are refused: a dropped folder can be anything.
const MAX_COPY_BYTES: u64 = 512 << 20;
/// The dialog closes as Deny if left unanswered.
const DIALOG_TIMEOUT_SECONDS: u32 = 60;

/// Serve requests one at a time: one dialog at a time.
pub(super) fn serve(bind: SocketAddr, egress: &Egress) {
    let listener = match TcpListener::bind(bind) {
        Ok(listener) => listener,
        Err(error) => return eprintln!("file requests: cannot listen on {bind}: {error}"),
    };
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let Some(sandbox_id) = stream.peer_addr().ok().and_then(|peer| egress.sandbox_of(peer.ip()))
        else {
            continue;
        };
        if let Err(error) = handle_file_request(&mut stream, &sandbox_id) {
            eprintln!("file requests from {sandbox_id} failed: {error:#}");
            respond(&mut stream, "500 Internal Server Error", "text/plain", b"");
        }
    }
}

fn handle_file_request(stream: &mut TcpStream, sandbox_id: &str) -> Result<()> {
    let request = read_request(stream, MAX_REQUEST_BYTES)?;
    let requested = String::from_utf8(request.body)?;
    let workspace = registry::list()?
        .into_iter()
        .find(|sandbox| sandbox.id == sandbox_id)
        .map(|sandbox| sandbox.workspace)
        .context("sandbox not in the registry")?;
    // Inside the workspace, the container has them; a missing one was deleted there on purpose.
    let paths: Vec<PathBuf> = requested
        .lines()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.exists() && !path.starts_with(&workspace))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if paths.is_empty() || !ask_user_permission(sandbox_id, &paths)? {
        respond(stream, "200 OK", "application/x-tar", b"");
        return Ok(());
    }
    let size: u64 = paths.iter().map(|path| size_of(path)).sum();
    ensure!(size <= MAX_COPY_BYTES, "{size} bytes asked for, more than {MAX_COPY_BYTES}");
    send_archive(stream, &paths)
}

/// Ask on the Mac. Unanswered within `DIALOG_TIMEOUT_SECONDS`: denied.
fn ask_user_permission(sandbox_id: &str, paths: &[PathBuf]) -> Result<bool> {
    let list: Vec<String> = paths.iter().map(|path| path.display().to_string()).collect();
    let message = format!(
        "Sandbox {sandbox_id} asks for these files from this Mac:\n\n{}\n\nCopy them into the sandbox?",
        list.join("\n")
    );
    let script = format!(
        "display dialog {} with title \"container-sandbox\" buttons {{\"Deny\", \"Allow\"}} \
         default button \"Deny\" cancel button \"Deny\" giving up after {DIALOG_TIMEOUT_SECONDS}",
        quote_for_applescript(&message)
    );
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    let dialog_result = String::from_utf8_lossy(&output.stdout);
    Ok(dialog_result.contains("button returned:Allow") && !dialog_result.contains("gave up:true"))
}

fn quote_for_applescript(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Bytes under `path`, symlinks not followed.
fn size_of(path: &Path) -> u64 {
    let Ok(metadata) = path.symlink_metadata() else { return 0 };
    if !metadata.is_dir() {
        return metadata.len();
    }
    std::fs::read_dir(path)
        .map(|entries| entries.flatten().map(|entry| size_of(&entry.path())).sum())
        .unwrap_or(0)
}

/// `paths` as a tar archive rooted at `/`, streamed: unpacked at the same paths in the container.
fn send_archive(stream: &mut TcpStream, paths: &[PathBuf]) -> Result<()> {
    let relative: Vec<&Path> = paths.iter().map(|path| path.strip_prefix("/").unwrap_or(path)).collect();
    let mut tar = Command::new("/usr/bin/tar")
        .args(["-c", "-f", "-", "-C", "/"])
        .args(&relative)
        // No `._` AppleDouble files for extended attributes.
        .env("COPYFILE_DISABLE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    // No Content-Length: the archive ends when the connection does.
    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-tar\r\nConnection: close\r\n\r\n")?;
    io::copy(&mut tar.stdout.take().context("no stdout")?, stream)?;
    tar.wait()?;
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
