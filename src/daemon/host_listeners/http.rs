//! The minimal HTTP the daemon's listeners on the host (open-url, clipboard, file requests) speak with sandboxes.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use anyhow::{Context, Result, ensure};

const READ_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct HostRequest {
    pub(super) path: String,
    pub(super) content_type: String,
    pub(super) body: Vec<u8>,
}

/// One HTTP request: its path and body, refused past `max_bytes` or `READ_TIMEOUT`.
pub(super) fn read_request(stream: &mut TcpStream, max_bytes: usize) -> Result<HostRequest> {
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    let mut request = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let read = stream.read(&mut chunk)?;
        ensure!(read > 0, "connection closed mid-request");
        request.extend_from_slice(&chunk[..read]);
        ensure!(request.len() <= max_bytes, "request too large");
        let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = std::str::from_utf8(&request[..end])?;
        let path = head
            .lines()
            .next()
            .and_then(|line| line.split(' ').nth(1))
            .context("no request line")?
            .to_owned();
        let header = |wanted: &str| {
            head.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case(wanted).then(|| value.trim().to_owned())
            })
        };
        let length: usize = header("content-length").context("no Content-Length")?.parse()?;
        let content_type = header("content-type").unwrap_or_default();
        let body = end + 4;
        if request.len() >= body + length {
            return Ok(HostRequest {
                path,
                content_type,
                body: request[body..body + length].to_vec(),
            });
        }
    }
}

/// Answer with `status` (e.g. `200 OK`) and `body`.
pub(super) fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}
