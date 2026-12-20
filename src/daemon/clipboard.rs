//! The Mac's clipboard for sandboxes, served to Docker's `clipboard-bridge` running in the container
//! (github.com/docker/clipboardbridge). Agents read clipboard images natively over Wayland; the bridge
//! answers them there and fetches the image here. Text pasted in needs none of this: the terminal types it.
//!
//! - `POST /_sbx/clipboard` `{"type":"image/png"}` → the clipboard's PNG; empty when it holds none
//! - `POST /_sbx/clipboard-write` `{"text":…}`, or the text itself as `text/plain` → onto the clipboard
//!
//! The container's `xclip` / `wl-paste` / `wl-copy` (written by `sandbox.rs`) use the same endpoints:
//! Claude reads clipboard images by running those, not over Wayland.
//!
//! Contents are never logged.

use std::io::Write;
use std::net::{SocketAddr, TcpListener};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::host_http::{read_request, respond};
use crate::egress::Egress;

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
            "/_sbx/clipboard" => {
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
            "/_sbx/clipboard-write" => {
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
