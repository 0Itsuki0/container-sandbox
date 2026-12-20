//! Opens a sandbox's URL in the Mac's default browser. Rules follow sbx's `open-url@1`:
//! only absolute http(s) URLs with a host, a fixed opener, bounded requests, rate-limited
//! launches, and URLs are never logged (they can hold login codes).
//!
//! A login URL whose `redirect_uri` is `http://localhost:<port>` gets that port forwarded from
//! the Mac into the sandbox's own loopback, where the agent's callback server listens.

use std::io;
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use http::Uri;

use super::http::{read_request, respond};
use super::write_executable;
use crate::egress::Egress;
use crate::sandbox::registry;

/// The listener's port, next to the proxy's.
pub(super) const PORT: u16 = 3129;
/// In the sandbox's `bin` dir: `HELPER`, under the name programs run to open a URL.
const HELPER_FILE: &str = "xdg-open";
/// Asks the host to open one http(s) URL. Installed as `xdg-open` and set as `BROWSER`.
const HELPER: &str = r#"#!/bin/sh
[ "$#" -eq 1 ] || { echo "usage: xdg-open URL" >&2; exit 2; }
curl -sf --noproxy '*' -m 5 --data-binary "$1" "$CONTAINER_SANDBOX_OPEN_URL" >/dev/null && exit 0
echo "Open this URL: $1" >&2
exit 1
"#;

pub(super) fn write_helpers(bin: &Path) -> Result<()> {
    write_executable(&bin.join(HELPER_FILE), HELPER)
}

/// `BROWSER`: the helper, for programs that open URLs that way. The helper's listener URL.
pub(super) fn container_env(gateway: Ipv4Addr, bin_in_container: &str) -> Vec<String> {
    vec![
        format!("BROWSER={bin_in_container}/{HELPER_FILE}"),
        format!("CONTAINER_SANDBOX_OPEN_URL=http://{gateway}:{PORT}"),
    ]
}

const MAX_REQUEST_BYTES: usize = 8 * 1024;
const MIN_OPEN_INTERVAL: Duration = Duration::from_secs(1);
/// How long a login's callback port stays forwarded.
const CALLBACK_FORWARD_DURATION: Duration = Duration::from_secs(300);

/// Serve requests one at a time, so at most one is ever pending.
pub(super) fn serve(bind: SocketAddr, egress: &Egress) {
    let listener = match TcpListener::bind(bind) {
        Ok(listener) => listener,
        Err(error) => return eprintln!("open-url: cannot listen on {bind}: {error}"),
    };
    let mut last_open: Option<Instant> = None;
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        // Only registered sandboxes.
        let Some(sandbox_name) = stream.peer_addr().ok().and_then(|peer| egress.sandbox_of(peer.ip()))
        else {
            continue;
        };
        let url = read_request(&mut stream, MAX_REQUEST_BYTES)
            .and_then(|request| Ok(String::from_utf8(request.body)?));
        let status = match url.and_then(|url| validate_url(&url).map(|()| url)) {
            Err(_) => "400 Bad Request",
            Ok(_) if last_open.is_some_and(|last| last.elapsed() < MIN_OPEN_INTERVAL) => {
                "429 Too Many Requests"
            }
            Ok(url) => {
                last_open = Some(Instant::now());
                // Listening before the browser opens, so the redirect can't arrive first.
                if let Some(port) = localhost_callback_port(&url) {
                    match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
                        Ok(listener) => {
                            thread::spawn(move || forward_callback(listener, &sandbox_name, port));
                        }
                        Err(error) => eprintln!("open-url: cannot forward callback port {port}: {error}"),
                    }
                }
                if open_in_browser(&url) { "204 No Content" } else { "502 Bad Gateway" }
            }
        };
        respond(&mut stream, status, "text/plain", b"");
    }
}

/// An absolute http(s) URL with a host, and nothing a shell or opener could misread.
fn validate_url(url: &str) -> Result<()> {
    if url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\') {
        bail!("whitespace, control character or backslash");
    }
    let uri: Uri = url.parse()?;
    ensure!(matches!(uri.scheme_str(), Some("http" | "https")), "not http(s)");
    let authority = uri.authority().context("no host")?;
    ensure!(!authority.host().is_empty(), "no host");
    ensure!(!authority.as_str().contains('@'), "embedded credentials");
    Ok(())
}

/// The port of a `redirect_uri=http://localhost:<port>/…` (or `127.0.0.1`) in `url`'s query.
fn localhost_callback_port(url: &str) -> Option<u16> {
    let uri: Uri = url.parse().ok()?;
    let redirect = uri
        .query()?
        .split('&')
        .find_map(|pair| pair.strip_prefix("redirect_uri="))?;
    let redirect: Uri = percent_decode(redirect)?.parse().ok()?;
    if !matches!(redirect.host()?, "localhost" | "127.0.0.1") {
        return None;
    }
    redirect.port_u16()
}

fn percent_decode(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        match byte {
            b'%' => {
                let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
                bytes.push(u8::from_str_radix(hex, 16).ok()?);
                rest = &tail[2..];
            }
            b'+' => {
                bytes.push(b' ');
                rest = tail;
            }
            _ => {
                bytes.push(byte);
                rest = tail;
            }
        }
    }
    String::from_utf8(bytes).ok()
}

/// Bridge each connection to the Mac's `127.0.0.1:port` into the sandbox, for `CALLBACK_FORWARD_DURATION`.
fn forward_callback(listener: TcpListener, sandbox_name: &str, port: u16) {
    if listener.set_nonblocking(true).is_err() {
        return;
    }
    let deadline = Instant::now() + CALLBACK_FORWARD_DURATION;
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((stream, _)) => {
                let sandbox_name = sandbox_name.to_owned();
                thread::spawn(move || {
                    if let Err(error) = bridge_into_sandbox(&sandbox_name, port, stream) {
                        eprintln!("open-url: callback forward failed: {error:#}");
                    }
                });
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => return,
        }
    }
}

/// One connection, into the sandbox's own `127.0.0.1:port`: the agent's callback server listens
/// on its loopback only, so `container exec` + bash's `/dev/tcp` is the way in.
fn bridge_into_sandbox(sandbox_name: &str, port: u16, stream: TcpStream) -> Result<()> {
    stream.set_nonblocking(false)?;
    let container_id = registry::find(sandbox_name)?
        .with_context(|| format!("no sandbox {sandbox_name}"))?
        .container_id;
    // fd 4 = our stdin: bash gives a background command /dev/null otherwise.
    // Foreground copies server → us and exits when the server closes, which ends the exec.
    let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port} 4<&0; cat <&4 >&3 & cat <&3");
    let mut child = Command::new("container")
        .args(["exec", "-i", &container_id, "bash", "-c", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let (mut to_sandbox, mut from_sandbox) = (
        child.stdin.take().context("no stdin")?,
        child.stdout.take().context("no stdout")?,
    );
    let (mut from_browser, mut to_browser) = (stream.try_clone()?, stream);
    thread::spawn(move || io::copy(&mut from_browser, &mut to_sandbox));
    let _ = io::copy(&mut from_sandbox, &mut to_browser);
    let _ = to_browser.shutdown(Shutdown::Both);
    let _ = child.kill();
    let _ = child.wait();
    Ok(())
}

/// The fixed opener, with the URL as its one argument. It starts with `http`, so it can't be an option.
fn open_in_browser(url: &str) -> bool {
    Command::new("/usr/bin/open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_http_and_https_urls() {
        assert!(validate_url("https://claude.ai/oauth/authorize?code=true&state=x").is_ok());
        assert!(validate_url("http://example.com").is_ok());
    }

    #[test]
    fn finds_localhost_callback_port() {
        let url = "https://claude.ai/oauth/authorize?code=true&client_id=x&redirect_uri=http%3A%2F%2Flocalhost%3A46333%2Fcallback&state=y";
        assert_eq!(localhost_callback_port(url), Some(46333));
        let url = "https://x.com/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A8080%2Fcb";
        assert_eq!(localhost_callback_port(url), Some(8080));
        let url = "https://claude.ai/oauth/authorize?redirect_uri=https%3A%2F%2Fplatform.claude.com%2Foauth%2Fcode%2Fcallback";
        assert_eq!(localhost_callback_port(url), None);
        assert_eq!(localhost_callback_port("https://example.com/"), None);
    }

    #[test]
    fn rejects_everything_else() {
        for url in [
            "/Applications/Terminal.app",
            "file:///etc/passwd",
            "ssh://host",
            "https://user:pass@example.com",
            "https://example.com/a b",
            "https://example.com/a\\b",
            "-a Terminal",
            "https://",
            "",
        ] {
            assert!(validate_url(url).is_err(), "{url:?} must be rejected");
        }
    }
}
