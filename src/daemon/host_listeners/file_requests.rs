//! Files from the Mac named in a sandbox prompt: a path dropped into the terminal only types the path,
//! which doesn't exist in the container. The agent's prompt hook (`HOOK`) sends the prompt here. The
//! absolute paths in it that exist on the Mac, outside the workspace, are listed in a dialog, every
//! time: the ones chosen go back as a tar archive, unpacked at the same paths in the container,
//! replacing an earlier copy with the Mac's version of now. A folder goes whole.
//!
//! Anything in the container can call this, not only the hook: an unexpected dialog is the defence.

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::http::{read_request, respond};
use super::{DIALOG_TIMEOUT_SECONDS, quote_for_applescript, run_applescript_dialog, write_executable};
use crate::daemon::egress_proxy::EgressProxy;
use crate::sandbox::registry;

/// The listener's port.
pub(super) const PORT: u16 = 3131;
/// The agent's prompt hook: sends the hook event (`{"prompt": …, …}`) unchanged, unpacks the files
/// that come back at their paths. Always succeeds, so it never blocks a prompt.
const HOOK: &str = r#"#!/bin/sh
curl -s --noproxy '*' -m 120 --data-binary @- "$CONTAINER_SANDBOX_FILE_REQUESTS" | sudo -n tar -x --no-same-owner -C / 2>/dev/null
exit 0
"#;
/// In the sandbox's `bin` dir: `HOOK`.
const HOOK_FILE: &str = "file-request-hook";
/// Prose punctuation a path may be followed by: "see /a/b." names /a/b.
const TRAILING_PUNCTUATION: [char; 7] = ['.', ',', ';', ':', ')', '!', '?'];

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

/// The hook event the hook sends: a prompt.
const MAX_REQUEST_BYTES: usize = 4 << 20;
/// Larger copies are refused: a dropped folder can be anything.
const MAX_COPY_BYTES: u64 = 512 << 20;

/// Serve requests one at a time: one dialog at a time.
pub(super) fn serve(bind: SocketAddr, egress_proxy: &EgressProxy) {
    let listener = match TcpListener::bind(bind) {
        Ok(listener) => listener,
        Err(error) => return eprintln!("file requests: cannot listen on {bind}: {error}"),
    };
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let Some(sandbox_name) = stream.peer_addr().ok().and_then(|peer| egress_proxy.sandbox_of(peer.ip()))
        else {
            continue;
        };
        if let Err(error) = handle_file_request(&mut stream, &sandbox_name) {
            eprintln!("file requests from {sandbox_name} failed: {error:#}");
            respond(&mut stream, "500 Internal Server Error", "text/plain", b"");
        }
    }
}

fn handle_file_request(stream: &mut TcpStream, sandbox_name: &str) -> Result<()> {
    #[derive(Deserialize)]
    struct HookEvent {
        prompt: String,
    }
    let request = read_request(stream, MAX_REQUEST_BYTES)?;
    let prompt = serde_json::from_slice::<HookEvent>(&request.body)?.prompt;
    let sandbox = registry::find(sandbox_name)?.context("sandbox not in the registry")?;
    // Inside the workspace, or a volume mounted at its own path, the container has them.
    let mounted_at_same_path: Vec<&Path> = std::iter::once(sandbox.workspace.as_path())
        .chain(sandbox.volumes.iter().filter_map(|volume| volume.host_path_at_same_path()))
        .collect();
    let paths: Vec<PathBuf> = mac_paths_in(&prompt)
        .into_iter()
        // Compared as the real paths: `/tmp/…` is `/private/tmp/…` on macOS.
        .filter(|path| {
            let real = path.canonicalize().unwrap_or_else(|_| path.clone());
            !mounted_at_same_path.iter().any(|mounted| real.starts_with(mounted))
        })
        .collect();
    let paths = if paths.is_empty() { paths } else { ask_to_copy(sandbox_name, &paths)? };
    if paths.is_empty() {
        respond(stream, "200 OK", "application/x-tar", b"");
        return Ok(());
    }
    let size: u64 = paths.iter().map(|path| size_of(path)).sum();
    ensure!(size <= MAX_COPY_BYTES, "{size} bytes asked for, more than {MAX_COPY_BYTES}");
    send_archive(stream, &paths)
}

/// The absolute paths in `prompt` that exist on this Mac. With prose punctuation after a path,
/// whichever spelling exists.
fn mac_paths_in(prompt: &str) -> BTreeSet<PathBuf> {
    absolute_paths_in(prompt)
        .into_iter()
        .filter_map(|path| {
            let trimmed = path.trim_end_matches(TRAILING_PUNCTUATION).to_owned();
            [path, trimmed].into_iter().map(PathBuf::from).find(|path| path.is_absolute() && path.exists())
        })
        .collect()
}

/// The absolute paths in `prompt`, as terminals type dropped files: `/a/b`, `/a/my\ file`,
/// `'/a/my file'`, `"/a/my file"`.
fn absolute_paths_in(prompt: &str) -> Vec<String> {
    let chars: Vec<char> = prompt.chars().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let starts_word = i == 0 || chars[i - 1].is_whitespace() || matches!(chars[i - 1], '(' | '[');
        if starts_word && matches!(chars[i], '\'' | '"') && chars.get(i + 1) == Some(&'/') {
            let quote = chars[i];
            if let Some(end) = chars[i + 1..].iter().position(|&c| c == quote) {
                found.push(chars[i + 1..i + 1 + end].iter().collect());
                i += end + 2;
                continue;
            }
        }
        if starts_word && chars[i] == '/' {
            let mut path = String::new();
            while i < chars.len() && !chars[i].is_whitespace() {
                // A backslash escapes the next character, e.g. a space.
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 1;
                }
                path.push(chars[i]);
                i += 1;
            }
            found.push(path);
            continue;
        }
        i += 1;
    }
    found
}

/// Ask on the Mac which of `paths` to copy, none chosen at first. Denied, unanswered within
/// `DIALOG_TIMEOUT_SECONDS` or failed: none.
fn ask_to_copy(sandbox_name: &str, paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let items: Vec<String> = paths.iter().map(|path| quote_for_applescript(&path.display().to_string())).collect();
    let prompt = format!("Sandbox {sandbox_name} asks for these files from this Mac. Choose the ones to copy into it:");
    // One chosen path per line: a path can contain the `, ` AppleScript joins a list with.
    let script = format!(
        "set chosen to choose from list {{{}}} with title \"container-sandbox\" with prompt {} \
         default items {{}} OK button name \"Allow\" cancel button name \"Deny\" with multiple selections allowed\n\
         if chosen is false then return \"\"\n\
         set AppleScript's text item delimiters to linefeed\n\
         return chosen as text",
        items.join(", "),
        quote_for_applescript(&prompt)
    );
    let Some(output) = run_applescript_dialog(&script)? else {
        eprintln!("file requests from {sandbox_name}: unanswered for {DIALOG_TIMEOUT_SECONDS}s, none copied");
        return Ok(Vec::new());
    };
    let chosen = String::from_utf8_lossy(&output.stdout);
    let chosen: BTreeSet<&str> = chosen.lines().collect();
    // Only what was offered: the dialog's answer is matched back, never taken as a path.
    Ok(paths.iter().filter(|path| chosen.contains(path.display().to_string().as_str())).cloned().collect())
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
    fn finds_paths_as_terminals_type_them() {
        let prompt = r#"look at /tmp/a/shot.png and /tmp/a/my\ file.txt, also '/tmp/a/q d' "/tmp/a/dq" (/tmp/a/x). not a/b or http://x/y"#;
        assert_eq!(
            absolute_paths_in(prompt),
            ["/tmp/a/shot.png", "/tmp/a/my file.txt,", "/tmp/a/q d", "/tmp/a/dq", "/tmp/a/x)."]
        );
    }

    #[test]
    fn keeps_paths_on_the_mac_trimming_prose_punctuation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("my file.txt");
        std::fs::write(&file, "x")?;
        let escaped = file.display().to_string().replace(' ', "\\ ");
        let prompt = format!("see {escaped}. and /nonexistent/thing");
        assert_eq!(mac_paths_in(&prompt).into_iter().collect::<Vec<_>>(), [file]);
        Ok(())
    }
}
