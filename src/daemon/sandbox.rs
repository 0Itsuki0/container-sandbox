//! One sandbox's setup and teardown: its network, proxy route and registry entry.

use std::net::Ipv4Addr;
use std::process::{Command, Stdio};
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

use super::{ContainerConfig, SessionRequest};
use crate::agent;
use crate::egress::{Egress, Subnet};
use crate::registry::{self, Sandbox};

/// Serializes registry writes from concurrent sandboxes.
static REGISTRY_LOCK: Mutex<()> = Mutex::new(());

pub(super) fn setup_sandbox(egress: &Egress, request: &SessionRequest) -> Result<ContainerConfig> {
    let provider = agent::get(&request.agent, request.api_key.as_deref())
        .with_context(|| format!("unsupported agent: {}", request.agent))?;
    let network = network_name(&request.id);
    run_container(&["network", "create", "--internal", &network])?;
    let (subnet, gateway) = network_subnet_and_gateway(&network)?;
    egress.add(&request.id, subnet, vec![provider.clone()])?;
    {
        let _guard = REGISTRY_LOCK.lock().unwrap();
        registry::add(Sandbox {
            id: request.id.clone(),
            agent: request.agent.clone(),
            container_id: request.id.clone(),
        })?;
    }
    Ok(ContainerConfig {
        network,
        gateway,
        image: provider.image().to_owned(),
        startup_script: provider.startup_script(),
    })
}

/// Undo `setup_sandbox`, whatever part of it ran. Errors are ignored: each step may not have happened.
pub(super) fn teardown_sandbox(egress: Option<&Egress>, id: &str) {
    if let Some(egress) = egress {
        egress.remove(id);
    }
    let _ = run_container(&["stop", id]);
    let _ = run_container(&["network", "delete", &network_name(id)]);
    let _guard = REGISTRY_LOCK.lock().unwrap();
    let _ = registry::remove(id);
}

fn network_name(id: &str) -> String {
    format!("container-sandbox-{id}")
}

/// `network`'s subnet and gateway, as `container` assigned them.
fn network_subnet_and_gateway(network: &str) -> Result<(Subnet, Ipv4Addr)> {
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
        serde_json::from_str(&run_container(&["network", "ls", "--format", "json"])?)?;
    let network = networks
        .into_iter()
        .find(|candidate| candidate.id == network)
        .ok_or_else(|| anyhow!("network {network} not found after creating it"))?;
    Ok((network.status.ipv4_subnet.parse()?, network.status.ipv4_gateway))
}

/// Run `container args…`, returning its stdout.
fn run_container(args: &[&str]) -> Result<String> {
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
