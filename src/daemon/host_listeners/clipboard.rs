//! The Mac's clipboard for sandboxes, served to Docker's `clipboard-bridge` running in the container
//! (github.com/docker/clipboardbridge). Agents read clipboard images natively over Wayland; the bridge
//! answers them there and fetches the image here. Text pasted in needs none of this: the terminal types it.
//!
//! Endpoints: `READ_PATH`, `WRITE_PATH`.
//!
//! The container's `xclip` / `wl-paste` / `wl-copy` (written by `sandbox.rs`) use the same endpoints:
//! Claude reads clipboard images by running those, not over Wayland.
//!
//! Contents are never logged.

use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::http::{read_request, respond};
use super::write_executable;
use crate::egress::Egress;

/// The listener's port.
pub(super) const PORT: u16 = 3130;
/// The endpoints, as Docker's `clipboard-bridge` calls them.
/// `{"type":"image/png"}` → the Mac clipboard's PNG, empty when it holds none.
const READ_PATH: &str = "/_sbx/clipboard";
/// `{"text":…}`, or the text itself as `text/plain` → onto the Mac clipboard.
const WRITE_PATH: &str = "/_sbx/clipboard-write";
/// In the sandbox's `bin` dir: `HELPER`; `TOOLS` link to it.
const HELPER_FILE: &str = "clipboard";
/// In the sandbox's `bin` dir, linked to `HELPER_FILE`: the tools agents run to read and write the clipboard.
const TOOLS: [&str; 3] = ["xclip", "wl-paste", "wl-copy"];
/// The agent's clipboard tools: `xclip`, `wl-paste`, `wl-copy` link to it. Answered by the daemon:
/// the Mac clipboard's image for a paste, the Mac clipboard for a copy. Text reads aren't served:
/// text pastes through the terminal.
const HELPER: &str = r#"#!/bin/sh
image() { curl -sf --noproxy '*' -m 10 -H 'Content-Type: application/json' -d '{"type":"image/png"}' "$CLIPBOARD_BRIDGE_PROXY_URL"; }
types() { [ "$(image | head -c 1 | wc -c)" -gt 0 ] && echo image/png; }
copy() { curl -sf --noproxy '*' -m 10 -H 'Content-Type: text/plain; charset=utf-8' --data-binary @- "$CLIPBOARD_BRIDGE_WRITE_PROXY_URL" >/dev/null; }
read_type() {
  case "$1" in
    TARGETS|list) types || exit 1 ;;
    image/png|image/*) data=$(image | base64) && [ -n "$data" ] && printf '%s' "$data" | base64 -d || exit 1 ;;
    *) exit 1 ;;
  esac
}
type="" output=""
case "$(basename "$0")" in
  xclip)
    while [ "$#" -gt 0 ]; do
      case "$1" in -t|-target) type="$2"; shift ;; -o|-out) output=1 ;; esac
      shift
    done
    if [ -n "$output" ]; then read_type "${type:-text/plain}"; else copy; fi ;;
  wl-paste)
    while [ "$#" -gt 0 ]; do
      case "$1" in -l|--list-types) type=list ;; -t|--type) type="$2"; shift ;; esac
      shift
    done
    read_type "${type:-text/plain}" ;;
  wl-copy)
    if [ "$#" -gt 0 ] && [ "${1#-}" = "$1" ]; then printf '%s' "$*" | copy; else copy; fi ;;
esac
"#;

pub(super) fn write_helpers(bin: &Path) -> Result<()> {
    write_executable(&bin.join(HELPER_FILE), HELPER)?;
    for tool in TOOLS {
        let link = bin.join(tool);
        let _ = std::fs::remove_file(&link);
        symlink(HELPER_FILE, link)?;
    }
    Ok(())
}

/// Lines giving the agent the Mac's clipboard, for both ways agents read it:
/// - running `xclip` / `wl-paste` (Claude): `HELPER`, pointed at the listener
/// - natively over Wayland (`arboard`): Docker's `clipboard-bridge`, if the image has it
pub(super) fn start_script_lines(gateway: Ipv4Addr) -> String {
    let url = format!("http://{gateway}:{PORT}");
    // Both read by `clipboard-bridge` and by `HELPER`.
    format!(
        "export CLIPBOARD_BRIDGE_PROXY_URL={url}{READ_PATH} CLIPBOARD_BRIDGE_WRITE_PROXY_URL={url}{WRITE_PATH}\n\
         export XDG_RUNTIME_DIR=/tmp/xdg-runtime WAYLAND_DISPLAY=wayland-0\n\
         mkdir -p -m 700 \"$XDG_RUNTIME_DIR\"\n\
         if command -v clipboard-bridge >/dev/null; then clipboard-bridge >/dev/null 2>&1 & fi\n"
    )
}

/// The bridge's own limit on a copy is 1 MiB of text; JSON escaping can add to that.
const MAX_REQUEST_BYTES: usize = 2 << 20;

/// Serve requests one at a time.
pub(super) fn serve(bind: SocketAddr, egress: &Egress) {
    let listener = match TcpListener::bind(bind) {
        Ok(listener) => listener,
        Err(error) => return eprintln!("clipboard: cannot listen on {bind}: {error}"),
    };
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        // Only registered sandboxes.
        if !stream.peer_addr().is_ok_and(|peer| egress.sandbox_of(peer.ip()).is_some()) {
            continue;
        }
        let request = match read_request(&mut stream, MAX_REQUEST_BYTES) {
            Ok(request) => request,
            Err(_) => {
                respond(&mut stream, "400 Bad Request", "text/plain", b"");
                continue;
            }
        };
        match request.path.as_str() {
            READ_PATH => {
                #[derive(Deserialize)]
                struct Read {
                    r#type: String,
                }
                let image = serde_json::from_slice::<Read>(&request.body)
                    .ok()
                    .filter(|read| read.r#type == "image/png")
                    .and_then(|_| clipboard_png().ok())
                    .unwrap_or_default();
                respond(&mut stream, "200 OK", "image/png", &image);
            }
            WRITE_PATH => {
                #[derive(Deserialize)]
                struct Write {
                    text: String,
                }
                let text = if request.content_type.starts_with("text/plain") {
                    String::from_utf8(request.body).ok()
                } else {
                    serde_json::from_slice::<Write>(&request.body).ok().map(|write| write.text)
                };
                let status = match text {
                    Some(text) if set_clipboard_text(&text).is_ok() => "200 OK",
                    Some(_) => "502 Bad Gateway",
                    None => "400 Bad Request",
                };
                respond(&mut stream, status, "text/plain", b"");
            }
            _ => respond(&mut stream, "404 Not Found", "text/plain", b""),
        }
    }
}

/// The clipboard's image as PNG. Fails when it holds none.
fn clipboard_png() -> Result<Vec<u8>> {
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", "the clipboard as «class PNGf»"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    ensure!(output.status.success(), "no image on the clipboard");
    // Printed as `«data PNGf89504E47…»`.
    let text = String::from_utf8(output.stdout)?;
    let hex = text
        .split_once("PNGf")
        .and_then(|(_, rest)| rest.split_once('»'))
        .map(|(hex, _)| hex.trim())
        .context("unexpected osascript output")?;
    ensure!(hex.len() % 2 == 0, "odd hex length");
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).context("not hex"))
        .collect()
}

fn set_clipboard_text(text: &str) -> Result<()> {
    let mut pbcopy = Command::new("/usr/bin/pbcopy")
        // pbcopy reads stdin in the locale's encoding.
        .env("LC_CTYPE", "UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    pbcopy.stdin.take().context("no stdin")?.write_all(text.as_bytes())?;
    ensure!(pbcopy.wait()?.success(), "pbcopy failed");
    Ok(())
}
