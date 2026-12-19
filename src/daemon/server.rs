use std::fs::{File, Permissions};
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

use super::{Launch, Launched, OPEN_URL_PORT, PROXY_PORT, Reply, open_url};
use crate::agent;
use crate::egress::{Egress, Subnet};
use crate::paths;
use crate::registry::{self, Sandbox};

/// Asks the host to open one http(s) URL. Installed as `xdg-open` and set as `BROWSER`.
const OPEN_URL_HELPER: &str = r#"#!/bin/sh
[ "$#" -eq 1 ] || { echo "usage: xdg-open URL" >&2; exit 2; }
curl -sf --noproxy '*' -m 5 --data-binary "$1" "$CONTAINER_SANDBOX_OPEN_URL" >/dev/null && exit 0
echo "Open this URL: $1" >&2
exit 1
"#;

/// Serializes registry writes from concurrent sandboxes.
static REGISTRY: Mutex<()> = Mutex::new(());

/// Run the daemon. Returns at once if another daemon holds the lock.
pub fn run() -> Result<()> {
    std::fs::create_dir_all(paths::app_dir()?)?;
    let lock = File::create(paths::lock()?)?;
    if lock.try_lock().is_err() {
        return Ok(());
    }

    // Left by a daemon that died: their containers trust a CA that no longer exists.
    for sandbox in registry::list()? {
        teardown(None, &sandbox.id);
    }

    let any = Ipv4Addr::UNSPECIFIED;
    let egress = Arc::new(Egress::start(SocketAddr::from((any, PROXY_PORT)))?);
    write_mount(&egress)?;
    {
        let egress = egress.clone();
        thread::spawn(move || open_url::serve(SocketAddr::from((any, OPEN_URL_PORT)), &egress));
    }

    let socket = paths::socket()?;
    // Stale from a dead daemon; safe to remove while holding the lock.
    let _ = std::fs::remove_file(&socket);
    for connection in UnixListener::bind(&socket)?.incoming() {
        let Ok(connection) = connection else { continue };
        let egress = egress.clone();
        thread::spawn(move || {
            if let Err(error) = serve_cli(&egress, connection) {
                eprintln!("sandbox session failed: {error:#}");
            }
        });
    }
    Ok(())
}

/// The CA and the open-url helper, mounted into every container.
fn write_mount(egress: &Egress) -> Result<()> {
    let mount = paths::mount()?;
    std::fs::create_dir_all(mount.join("bin"))?;
    std::fs::write(mount.join("ca.pem"), egress.ca_cert_pem())?;
    let helper = mount.join("bin/xdg-open");
    std::fs::write(&helper, OPEN_URL_HELPER)?;
    std::fs::set_permissions(helper, Permissions::from_mode(0o755))?;
    Ok(())
}

/// One CLI: launch its sandbox, then tear it down when the CLI's connection closes.
fn serve_cli(egress: &Egress, connection: UnixStream) -> Result<()> {
    let mut reader = BufReader::new(connection.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let launch: Launch = serde_json::from_str(&line)?;

    let reply = match setup(egress, &launch) {
        Ok(launched) => Reply::Launched(launched),
        Err(error) => Reply::Error(format!("{error:#}")),
    };
    let launched = matches!(reply, Reply::Launched(_));
    writeln!(&connection, "{}", serde_json::to_string(&reply)?)?;
    if launched {
        // Blocks until the CLI exits or is killed.
        let _ = reader.read_line(&mut line);
    }
    teardown(Some(egress), &launch.id);
    Ok(())
}

fn setup(egress: &Egress, launch: &Launch) -> Result<Launched> {
    let provider = agent::get(&launch.agent, launch.api_key.as_deref())
        .with_context(|| format!("unsupported agent: {}", launch.agent))?;
    let network = network_name(&launch.id);
    container(&["network", "create", "--internal", &network])?;
    let (subnet, gateway) = network_address(&network)?;
    egress.add(&launch.id, subnet, vec![provider.clone()])?;
    {
        let _guard = REGISTRY.lock().unwrap();
        registry::add(Sandbox {
            id: launch.id.clone(),
            agent: launch.agent.clone(),
            container_id: launch.id.clone(),
        })?;
    }
    Ok(Launched {
        network,
        gateway,
        image: provider.image().to_owned(),
        startup_script: provider.startup_script(),
    })
}

/// Undo `setup`, whatever part of it ran. Errors are ignored: each step may not have happened.
fn teardown(egress: Option<&Egress>, id: &str) {
    if let Some(egress) = egress {
        egress.remove(id);
    }
    let _ = container(&["stop", id]);
    let _ = container(&["network", "delete", &network_name(id)]);
    let _guard = REGISTRY.lock().unwrap();
    let _ = registry::remove(id);
}

fn network_name(id: &str) -> String {
    format!("container-sandbox-{id}")
}

/// `network`'s subnet and gateway, as `container` assigned them.
fn network_address(network: &str) -> Result<(Subnet, Ipv4Addr)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Status {
        ipv4_subnet: String,
        ipv4_gateway: Ipv4Addr,
    }
    #[derive(Deserialize)]
    struct Network {
        id: String,
        status: Status,
    }
    let networks: Vec<Network> =
        serde_json::from_str(&container(&["network", "ls", "--format", "json"])?)?;
    let network = networks
        .into_iter()
        .find(|candidate| candidate.id == network)
        .ok_or_else(|| anyhow!("network {network} not found after creating it"))?;
    Ok((network.status.ipv4_subnet.parse()?, network.status.ipv4_gateway))
}

/// Run `container args…`, returning its stdout.
fn container(args: &[&str]) -> Result<String> {
    let output = Command::new("container")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("failed to run `container`")?;
    if !output.status.success() {
        bail!(
            "`container {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout)?)
}
