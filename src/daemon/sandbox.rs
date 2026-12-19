//! Sandboxes: each one a container, its own internal network, a proxy route, a registry entry.
//! `container` is the truth: the registry is checked against it on every operation.

use std::collections::HashMap;
use std::fs::Permissions;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;

use super::{CONTAINER_MOUNT_DIR, OPEN_URL_PORT, PROXY_PORT, SandboxStatus};
use crate::agent::{self, StartMode};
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

/// The host directory mounted into a sandbox, at the same path; its parents are empty placeholders.
pub(super) struct Workspace {
    pub(super) path: PathBuf,
    pub(super) read_only: bool,
}

pub(super) struct Sandboxes {
    egress: Arc<Egress>,
    /// One operation at a time: they read and write the registry and `container` state.
    operation: Mutex<()>,
}

impl Sandboxes {
    /// Drop registry entries `container` no longer has, give every sandbox its proxy route
    /// and this daemon's CA.
    pub(super) fn load(egress: Arc<Egress>) -> Result<Self> {
        let sandboxes = Self {
            egress,
            operation: Mutex::new(()),
        };
        sandboxes.reconcile()?;
        for sandbox in registry::list()? {
            sandboxes.route(&sandbox.id, &sandbox.agent, None)?;
            write_shared_files(&sandbox.id, sandboxes.egress.ca_cert_pem())?;
        }
        Ok(sandboxes)
    }

    /// Create sandbox `name` (or a new uuid) if missing, and write its `start.sh` for this run.
    /// Returns its id, and whether it's already running (a detached task).
    pub(super) fn prepare_run(
        &self,
        name: Option<String>,
        agent: &str,
        api_key: Option<&str>,
        detach: Option<&str>,
        workspace: &Workspace,
    ) -> Result<(String, bool)> {
        let _operation = self.operation.lock().unwrap();
        self.reconcile()?;
        let id = name.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut sandbox = match registry::list()?.into_iter().find(|sandbox| sandbox.id == id) {
            Some(sandbox) => {
                ensure!(
                    sandbox.agent == agent,
                    "sandbox {id} runs {}, not {agent}",
                    sandbox.agent
                );
                // Mounts are fixed when the container is created.
                let path = workspace.path.display().to_string();
                ensure!(
                    sandbox.workspace == path,
                    "sandbox {id} is for {}, not {path}",
                    sandbox.workspace
                );
                ensure!(
                    sandbox.read_only == workspace.read_only,
                    "sandbox {id} mounts its workspace {}",
                    if sandbox.read_only { "read-only (--ro)" } else { "read-write (no --ro)" }
                );
                sandbox
            }
            None => self.create(&id, agent, workspace)?,
        };
        // A fresh provider each run: this run's API key, or the OAuth one from Keychain.
        let provider = self.route(&id, agent, api_key)?;
        let running = container_states()?.get(&id).is_some_and(|state| state == "running");

        let session_id;
        let mode = match detach {
            Some(prompt) => {
                ensure!(!running, "sandbox {id} is running");
                session_id = uuid::Uuid::new_v4().to_string();
                sandbox.session_id = Some(session_id.clone());
                registry::add(sandbox)?;
                StartMode::Headless {
                    prompt,
                    session_id: &session_id,
                }
            }
            None => match &sandbox.session_id {
                Some(session_id) => StartMode::Resume { session_id },
                None => StartMode::Interactive,
            },
        };
        let script = format!(
            "export PATH={CONTAINER_MOUNT_DIR}/bin:$PATH\n{}",
            provider.startup_script(&mode)
        );
        std::fs::write(paths::sandbox_dir(&id)?.join("start.sh"), script)?;
        Ok((id, running))
    }

    pub(super) fn stop(&self, id: &str) -> Result<()> {
        let _operation = self.operation.lock().unwrap();
        self.reconcile()?;
        ensure!(self.find(id)?.is_some(), "no sandbox {id}");
        run_container(&["stop", id])?;
        Ok(())
    }

    /// Stop if running, then remove its container, network, credentials, files, registry entry.
    pub(super) fn rm(&self, id: &str) -> Result<()> {
        let _operation = self.operation.lock().unwrap();
        self.reconcile()?;
        let sandbox = self.find(id)?.ok_or_else(|| anyhow!("no sandbox {id}"))?;
        let _ = run_container(&["stop", id]);
        run_container(&["rm", id])?;
        self.forget(&sandbox)
    }

    pub(super) fn prune(&self) -> Result<()> {
        let stopped: Vec<String> = {
            let _operation = self.operation.lock().unwrap();
            self.reconcile()?;
            let states = container_states()?;
            registry::list()?
                .into_iter()
                .filter(|sandbox| states.get(&sandbox.id).is_none_or(|state| state != "running"))
                .map(|sandbox| sandbox.id)
                .collect()
        };
        for id in stopped {
            self.rm(&id)?;
        }
        Ok(())
    }

    pub(super) fn ls(&self) -> Result<Vec<SandboxStatus>> {
        let _operation = self.operation.lock().unwrap();
        self.reconcile()?;
        let states = container_states()?;
        Ok(registry::list()?
            .into_iter()
            .map(|sandbox| SandboxStatus {
                state: states.get(&sandbox.id).cloned().unwrap_or_default(),
                id: sandbox.id,
                agent: sandbox.agent,
                created: sandbox.created,
                workspace: sandbox.workspace,
                read_only: sandbox.read_only,
            })
            .collect())
    }

    pub(super) fn any_running(&self) -> Result<bool> {
        let states = container_states()?;
        Ok(registry::list()?
            .iter()
            .any(|sandbox| states.get(&sandbox.id).is_some_and(|state| state == "running")))
    }

    fn find(&self, id: &str) -> Result<Option<Sandbox>> {
        Ok(registry::list()?.into_iter().find(|sandbox| sandbox.id == id))
    }

    /// Network, files, container, registry entry. Undone if any step fails.
    fn create(&self, id: &str, agent: &str, workspace: &Workspace) -> Result<Sandbox> {
        let image = agent::get(agent, None)
            .with_context(|| format!("unsupported agent: {agent}"))?
            .image();
        let network = network_name(id);
        run_container(&["network", "create", "--internal", &network])?;
        let created = (|| {
            let (_, gateway) = network_subnet_and_gateway(&network)?;
            write_shared_files(id, self.egress.ca_cert_pem())?;
            create_container(id, &network, gateway, image, workspace)?;
            let sandbox = Sandbox {
                id: id.to_owned(),
                agent: agent.to_owned(),
                image: image.to_owned(),
                created: chrono::Utc::now().to_rfc3339(),
                session_id: None,
                workspace: workspace.path.display().to_string(),
                read_only: workspace.read_only,
            };
            registry::add(sandbox.clone())?;
            Ok(sandbox)
        })();
        if created.is_err() {
            let _ = run_container(&["rm", id]);
            let _ = run_container(&["network", "delete", &network]);
            let _ = std::fs::remove_dir_all(paths::sandbox_dir(id)?);
        }
        created
    }

    /// Give `id` a proxy route with a new provider holding `api_key`, or Keychain's OAuth.
    fn route(
        &self,
        id: &str,
        agent: &str,
        api_key: Option<&str>,
    ) -> Result<Arc<dyn agent::AgentProvider>> {
        let provider = agent::get(agent, api_key)
            .with_context(|| format!("unsupported agent: {agent}"))?;
        let (subnet, _) = network_subnet_and_gateway(&network_name(id))?;
        self.egress.remove(id);
        self.egress.add(id, subnet, vec![provider.clone()])?;
        Ok(provider)
    }

    /// Drop every registry entry whose container is gone (e.g. `container rm` by hand).
    fn reconcile(&self) -> Result<()> {
        let states = container_states()?;
        for sandbox in registry::list()? {
            if !states.contains_key(&sandbox.id) {
                self.forget(&sandbox)?;
            }
        }
        Ok(())
    }

    /// Everything of `sandbox` but its container.
    fn forget(&self, sandbox: &Sandbox) -> Result<()> {
        self.egress.remove(&sandbox.id);
        // Refused while a container refers to it: the container goes first.
        let _ = run_container(&["network", "delete", &network_name(&sandbox.id)]);
        if let Some(provider) = agent::get(&sandbox.agent, None) {
            Egress::delete_credential(&sandbox.id, provider.as_ref())?;
        }
        let _ = std::fs::remove_dir_all(paths::sandbox_dir(&sandbox.id)?);
        registry::remove(&sandbox.id)
    }
}

/// The CA and the open-url helper in the sandbox's mounted dir.
fn write_shared_files(id: &str, ca_pem: &str) -> Result<()> {
    let dir = paths::sandbox_dir(id)?;
    std::fs::create_dir_all(dir.join("bin"))?;
    std::fs::write(dir.join("ca.pem"), ca_pem)?;
    let helper = dir.join("bin/xdg-open");
    std::fs::write(&helper, OPEN_URL_HELPER)?;
    std::fs::set_permissions(helper, Permissions::from_mode(0o755))?;
    Ok(())
}

/// The container, created once: agent as its main process via `start.sh`, rewritten each run.
fn create_container(
    id: &str,
    network: &str,
    gateway: Ipv4Addr,
    image: &str,
    workspace: &Workspace,
) -> Result<()> {
    let mount = format!("{}:{CONTAINER_MOUNT_DIR}", paths::sandbox_dir(id)?.display());
    let path = workspace.path.display().to_string();
    // `--mount` separates its fields with commas.
    ensure!(!path.contains(','), "workspace path can't contain a comma: {path}");
    let mut workspace_mount = format!("type=virtiofs,source={path},target={path}");
    if workspace.read_only {
        workspace_mount.push_str(",readonly");
    }
    let proxy = format!("http://{gateway}:{PROXY_PORT}");
    let env = [
        format!("HTTPS_PROXY={proxy}"),
        format!("HTTP_PROXY={proxy}"),
        format!("https_proxy={proxy}"),
        format!("http_proxy={proxy}"),
        format!("NODE_EXTRA_CA_CERTS={CONTAINER_MOUNT_DIR}/ca.pem"),
        format!("BROWSER={CONTAINER_MOUNT_DIR}/bin/xdg-open"),
        format!("CONTAINER_SANDBOX_OPEN_URL=http://{gateway}:{OPEN_URL_PORT}"),
    ];
    let start = format!("{CONTAINER_MOUNT_DIR}/start.sh");
    let mut args = vec!["create", "-t", "-i", "--name", id, "--network", network];
    args.extend(["--cap-drop", "NET_RAW", "-v", &mount]);
    args.extend(["--mount", &workspace_mount, "-w", &path]);
    for variable in &env {
        args.extend(["-e", variable]);
    }
    args.extend(["--entrypoint", "sh", image, &start]);
    run_container(&args)?;
    Ok(())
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
        .ok_or_else(|| anyhow!("network {network} not found"))?;
    Ok((network.status.ipv4_subnet.parse()?, network.status.ipv4_gateway))
}

/// Every container's state (`running`, `stopped`, …), by id.
fn container_states() -> Result<HashMap<String, String>> {
    #[derive(Deserialize)]
    struct Status {
        state: String,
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
