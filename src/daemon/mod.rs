//! The daemon: one per machine, like sbx's `sandboxd`. Owns the proxy, open-url, the networks
//! and the registry. A CLI asks it to launch a sandbox over a Unix socket, and keeps that
//! connection open for the sandbox's lifetime: when it closes, the daemon tears the sandbox down.

mod open_url;
mod server;

use std::io::{BufRead, BufReader, Write};
use std::net::Ipv4Addr;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::paths;

pub use server::run;

/// The proxy, on every sandbox network's gateway.
pub const PROXY_PORT: u16 = 3128;
/// The open-url listener, next to the proxy.
pub const OPEN_URL_PORT: u16 = 3129;
/// Where `paths::mount()` appears in the container.
pub const MOUNT: &str = "/mnt/container-sandbox";

#[derive(Serialize, Deserialize)]
struct Launch {
    id: String,
    agent: String,
    api_key: Option<String>,
}

/// What the CLI needs to run the container.
#[derive(Serialize, Deserialize)]
pub struct Launched {
    pub network: String,
    pub gateway: Ipv4Addr,
    pub image: String,
    pub startup_script: String,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Launched(Launched),
    Error(String),
}

/// A sandbox the daemon is running. Dropping it tells the daemon to tear the sandbox down.
pub struct Session {
    pub launched: Launched,
    _connection: UnixStream,
}

/// Ask the daemon to set up sandbox `id` running `agent`, starting the daemon if it isn't running.
pub fn launch(id: &str, agent: &str, api_key: Option<&str>) -> Result<Session> {
    let mut connection = connect()?;
    let launch = Launch {
        id: id.to_owned(),
        agent: agent.to_owned(),
        api_key: api_key.map(String::from),
    };
    writeln!(connection, "{}", serde_json::to_string(&launch)?)?;

    let mut line = String::new();
    BufReader::new(&connection).read_line(&mut line)?;
    match serde_json::from_str(&line).context("no reply from the daemon")? {
        Reply::Launched(launched) => Ok(Session {
            launched,
            _connection: connection,
        }),
        Reply::Error(error) => Err(anyhow!(error)),
    }
}

fn connect() -> Result<UnixStream> {
    let socket = paths::socket()?;
    if let Ok(connection) = UnixStream::connect(&socket) {
        return Ok(connection);
    }
    std::fs::create_dir_all(paths::app_dir()?)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths::log()?)?;
    Command::new(std::env::current_exe()?)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Its own process group: Ctrl-C in this terminal must not reach it.
        .process_group(0)
        .spawn()
        .context("failed to start the daemon")?;
    for _ in 0..50 {
        thread::sleep(Duration::from_millis(100));
        if let Ok(connection) = UnixStream::connect(&socket) {
            return Ok(connection);
        }
    }
    Err(anyhow!("the daemon did not start; see {}", paths::log()?.display()))
}
