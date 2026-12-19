//! Opens a sandbox's URL in the Mac's default browser. Rules follow sbx's `open-url@1`:
//! only absolute http(s) URLs with a host, a fixed opener, bounded requests, rate-limited
//! launches, and URLs are never logged (they can hold login codes).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use http::Uri;

use crate::egress::Egress;

const MAX_REQUEST: usize = 8 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const MIN_INTERVAL: Duration = Duration::from_secs(1);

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
        let known = stream.peer_addr().is_ok_and(|peer| egress.sandbox_of(peer.ip()).is_some());
        if !known {
            continue;
        }
        let status = match read_url(&mut stream).and_then(|url| validate(&url).map(|()| url)) {
            Err(_) => "400 Bad Request",
            Ok(_) if last_open.is_some_and(|last| last.elapsed() < MIN_INTERVAL) => {
                "429 Too Many Requests"
            }
            Ok(url) => {
                last_open = Some(Instant::now());
                if open(&url) { "204 No Content" } else { "502 Bad Gateway" }
            }
        };
        let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }
}

/// The body of one HTTP request: the URL.
fn read_url(stream: &mut TcpStream) -> Result<String> {
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    let mut request = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        let read = stream.read(&mut chunk)?;
        ensure!(read > 0, "connection closed mid-request");
        request.extend_from_slice(&chunk[..read]);
        ensure!(request.len() <= MAX_REQUEST, "request too large");
        let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = std::str::from_utf8(&request[..end])?;
        let length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse().ok())?
            })
            .context("no Content-Length")?;
        let body = end + 4;
        if request.len() >= body + length {
            return Ok(String::from_utf8(request[body..body + length].to_vec())?);
        }
    }
}

/// An absolute http(s) URL with a host, and nothing a shell or opener could misread.
fn validate(url: &str) -> Result<()> {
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

/// The fixed opener, with the URL as its one argument. It starts with `http`, so it can't be an option.
fn open(url: &str) -> bool {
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
        assert!(validate("https://claude.ai/oauth/authorize?code=true&state=x").is_ok());
        assert!(validate("http://example.com").is_ok());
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
            assert!(validate(url).is_err(), "{url:?} must be rejected");
        }
    }
}
