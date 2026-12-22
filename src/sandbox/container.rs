//! Apple's `container` CLI, as the daemon and the CLI use it: the only place that runs it.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::Ipv4Addr;
use std::process::{Child, Command, ExitStatus, Stdio};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

/// The CLI's program name.
const CONTAINER_CLI: &str = "container";

/// A sandbox container's state, as `container` reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerState {
    Running,
    Stopping,
    Stopped,
    /// Any other state `container` reports.
    #[default]
    #[serde(other)]
    Unknown,
}

impl fmt::Display for ContainerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Unknown => "unknown",
        })
    }
}

/// Sandbox `name`'s network: `--internal`, it reaches only the host.
pub(super) fn network_name(name: &str) -> String {
    format!("container-sandbox-{name}")
}

/// Container `id`'s image reference (`docker.io/sbx/claude:latest`), or `None` if there's no such container.
pub(super) fn container_image(id: &str) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct Image {
        reference: String,
    }
    #[derive(Deserialize)]
    struct Configuration {
        image: Image,
    }
    #[derive(Deserialize)]
    struct Container {
        configuration: Configuration,
    }
    // Fails when there's no such container.
    let Ok(output) = run_container(&["inspect", id]) else {
        return Ok(None);
    };
    let containers: Vec<Container> = serde_json::from_str(&output)?;
    Ok(containers.into_iter().next().map(|container| container.configuration.image.reference))
}

/// Running container `id`'s IPv4 address on its network.
pub(crate) fn container_ipv4(id: &str) -> Result<Ipv4Addr> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Network {
        ipv4_address: String,
    }
    #[derive(Deserialize)]
    struct Status {
        networks: Vec<Network>,
    }
    #[derive(Deserialize)]
    struct Container {
        status: Status,
    }
    let containers: Vec<Container> = serde_json::from_str(&run_container(&["inspect", id])?)?;
    let address = containers
        .into_iter()
        .next()
        .and_then(|container| container.status.networks.into_iter().next())
        .with_context(|| format!("container {id} has no network address"))?
        .ipv4_address;
    // `a.b.c.d/n`.
    Ok(address.split('/').next().unwrap_or_default().parse()?)
}

/// Every container's state, by id.
pub(super) fn container_states() -> Result<HashMap<String, ContainerState>> {
    #[derive(Deserialize)]
    struct Status {
        state: ContainerState,
    }
    #[derive(Deserialize)]
    struct Container {
        id: String,
        status: Status,
    }
    let containers: Vec<Container> =
        serde_json::from_str(&run_container(&["ls", "-a", "--format", "json"])?)?;
    Ok(containers
        .into_iter()
        .map(|container| (container.id, container.status.state))
        .collect())
}

/// Whether image `reference` is on this Mac.
pub(super) fn image_exists(reference: &str) -> bool {
    run_container(&["image", "inspect", reference]).is_ok()
}

/// The image references every container uses, ours or not.
pub(super) fn images_in_use() -> Result<HashSet<String>> {
    #[derive(Deserialize)]
    struct Image {
        reference: String,
    }
    #[derive(Deserialize)]
    struct Configuration {
        image: Image,
    }
    #[derive(Deserialize)]
    struct Container {
        configuration: Configuration,
    }
    let containers: Vec<Container> =
        serde_json::from_str(&run_container(&["ls", "-a", "--format", "json"])?)?;
    Ok(containers.into_iter().map(|container| container.configuration.image.reference).collect())
}

/// Run `container args…`, returning its stdout, showing nothing: for queries whose output is parsed,
/// and cleanups whose failure is expected.
pub(super) fn run_container(args: &[&str]) -> Result<String> {
    let output = Command::new(CONTAINER_CLI)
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

/// Run `container args…` for an action, its messages (stderr) shown to the user as it prints them:
/// its progress (e.g. `create`'s image download, `image rm`'s `Reclaimed 753.7 MB in disk space`) and
/// its errors. Its stdout, the name of what it acted on, isn't shown. Run by the daemon, they go to
/// its log.
pub(super) fn run_container_showing_messages(args: &[&str]) -> Result<()> {
    let status = Command::new(CONTAINER_CLI)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .context("failed to run `container`")?;
    ensure!(status.success(), "`container {}` failed", args.join(" "));
    Ok(())
}

/// Start container `id` attached to this terminal (`start -a -i`), until it stops.
pub(super) fn start_attached(id: &str) -> Result<ExitStatus> {
    Command::new(CONTAINER_CLI)
        .args(["start", "-a", "-i", id])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("failed to run `container`")
}

/// Run `command` in running container `id` (`exec -i`), its stdin and stdout piped to the caller.
pub(crate) fn exec_piped(id: &str, command: &[&str]) -> Result<Child> {
    Command::new(CONTAINER_CLI)
        .args(["exec", "-i", id])
        .args(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to run `container`")
}
