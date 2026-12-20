//! Sandboxes: each one a container, its own internal network, a proxy route, a registry entry.
//! `container` is the truth: the registry is checked against it on every operation.

use std::collections::HashMap;
use std::os::unix::fs::symlink;
use std::fs::Permissions;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;

use super::{CLIPBOARD_PORT, CLIPBOARD_READ_PATH, CLIPBOARD_WRITE_PATH, ContainerState, HOST_PATHS_PORT, OPEN_URL_PORT, PROXY_PORT, SandboxStatus, mirror};
use crate::agent::{self, Mount, StartMode};
use crate::egress::{Egress, Subnet};
use crate::paths;
use crate::registry::{self, Sandbox};
use crate::shell::quote;

/// The agent's clipboard tools: `xclip`, `wl-paste`, `wl-copy` link to it. Answered by the daemon:
/// the Mac clipboard's image for a paste, the Mac clipboard for a copy. Text reads aren't served:
/// text pastes through the terminal.
const CLIPBOARD_HELPER: &str = r#"#!/bin/sh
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

/// The agent's prompt hook: files the prompt names on the Mac, copied into the container.
const HOST_PATHS_HOOK: &str = include_str!("host_paths_hook.py");

/// Where `paths::sandbox_dir(id)` appears in the container.
const CONTAINER_MOUNT_DIR: &str = "/mnt/container-sandbox";
/// In `paths::sandbox_dir(id)`, so also under `CONTAINER_MOUNT_DIR`: the container's entrypoint.
const START_SCRIPT: &str = "start.sh";
/// In `paths::sandbox_dir(id)`: the egress proxy's CA, trusted by the agent.
const CA_CERT: &str = "ca.pem";
/// In `paths::sandbox_dir(id)`: the helpers, first on the agent's `PATH`.
const BIN_DIR: &str = "bin";
/// In `BIN_DIR`: `OPEN_URL_HELPER`, under the name programs run to open a URL.
const OPEN_URL_HELPER_FILE: &str = "xdg-open";
/// In `BIN_DIR`: `CLIPBOARD_HELPER`; the clipboard tools link to it.
const CLIPBOARD_HELPER_FILE: &str = "clipboard";
/// In `BIN_DIR`, linked to `CLIPBOARD_HELPER_FILE`: the tools agents run to read and write the clipboard.
const CLIPBOARD_TOOLS: [&str; 3] = ["xclip", "wl-paste", "wl-copy"];
/// In `BIN_DIR`: `HOST_PATHS_HOOK`.
const HOST_PATHS_HOOK_FILE: &str = "host-paths.py";
/// Where `paths::read_only_mirror_dir(id)` appears in the container, read-only.
const CONTAINER_READ_ONLY_SETTINGS_DIR: &str = "/mnt/container-sandbox-settings";
/// Where each read-write setting's mount source appears in the container, at its path in the config dir.
const CONTAINER_READ_WRITE_SETTINGS_DIR: &str = "/mnt/container-sandbox-read-write-settings";

/// Asks the host to open one http(s) URL. Installed as `xdg-open` and set as `BROWSER`.
const OPEN_URL_HELPER: &str = r#"#!/bin/sh
[ "$#" -eq 1 ] || { echo "usage: xdg-open URL" >&2; exit 2; }
curl -sf --noproxy '*' -m 5 --data-binary "$1" "$CONTAINER_SANDBOX_OPEN_URL" >/dev/null && exit 0
echo "Open this URL: $1" >&2
exit 1
"#;

/// The host directory mounted into a sandbox, at the same path; its parents are empty placeholders.
/// With the agent's host config dir, whose settings are shared alongside it.
pub(super) struct Workspace {
    pub(super) path: PathBuf,
    pub(super) read_only: bool,
    pub(super) config_home: PathBuf,
}

pub(super) struct Sandboxes {
    egress: Arc<Egress>,
    /// One operation at a time: they read and write the registry and `container` state.
    operation: Mutex<()>,
}

impl Sandboxes {
    /// Drop registry entries `container` no longer has, give every sandbox this daemon's CA.
    /// No proxy routes and no Keychain reads here: a sandbox gets its route when it's run.
    pub(super) fn load(egress: Arc<Egress>) -> Result<Self> {
        let sandboxes = Self {
            egress,
            operation: Mutex::new(()),
        };
        sandboxes.reconcile()?;
        for sandbox in registry::list()? {
            write_ca_and_helpers(&sandbox.id, sandboxes.egress.ca_cert_pem())?;
        }
        Ok(sandboxes)
    }

    /// Bring every sandbox's mirror up to date with the read-only settings of its config home.
    pub(super) fn mirror_all_read_only_settings(&self) {
        let Ok(sandboxes) = registry::list() else { return };
        for sandbox in sandboxes {
            let read_only: Vec<Mount> =
                setting_mounts(&sandbox).into_iter().filter(|mount| mount.read_only).collect();
            if let Err(error) = mirror_read_only_settings(&sandbox.id, &read_only) {
                eprintln!("settings sync for {} failed: {error:#}", sandbox.id);
            }
        }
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
        // A fresh provider each run: this run's API key, or the OAuth one from Keychain.
        let provider =
            agent::get(agent, api_key).with_context(|| format!("unsupported agent: {agent}"))?;
        let (mut sandbox, created) = match registry::list()?.into_iter().find(|sandbox| sandbox.id == id) {
            Some(sandbox) => {
                ensure!(
                    sandbox.agent == agent,
                    "sandbox {id} runs {}, not {agent}",
                    sandbox.agent
                );
                // Mounts are fixed when the container is created.
                ensure!(
                    sandbox.workspace == workspace.path,
                    "sandbox {id} is for {}, not {}",
                    sandbox.workspace.display(),
                    workspace.path.display()
                );
                ensure!(
                    sandbox.read_only == workspace.read_only,
                    "sandbox {id} mounts its workspace {}",
                    if sandbox.read_only { "read-only (--ro)" } else { "read-write (no --ro)" }
                );
                (sandbox, false)
            }
            None => (self.create(&id, agent, provider.as_ref(), workspace)?, true),
        };
        if sandbox.config_home != workspace.config_home {
            // The CLI chose to switch: the last session lives under the old home, so it isn't
            // found under the new one, and a new session starts.
            sandbox.config_home = workspace.config_home.clone();
            registry::add(sandbox.clone())?;
            // The old home's settings must not linger in the mirror.
            let _ = std::fs::remove_dir_all(paths::read_only_mirror_dir(&id)?);
        }
        self.add_route(&id, provider.clone())?;
        let running = container_states()?.get(&id).is_some_and(|state| *state == ContainerState::Running);

        if detach.is_some() {
            ensure!(!running, "sandbox {id} is running");
        }
        // A run resumes the sandbox's last session, attached or detached, whatever mode that ran
        // in, if it's there to resume (a task that failed early wrote none; it may have been deleted).
        // Otherwise a new one, with a known id kept as the sandbox's last session. Created by this
        // run: its id is already new (`create` asked this provider for it).
        if !created
            && !provider.session_exists(&workspace.config_home, &workspace.path, &sandbox.session_id)
        {
            sandbox.session_id = provider.new_session_id();
            registry::add(sandbox.clone())?;
        }
        let session_id = &sandbox.session_id;
        let mode = match detach {
            Some(prompt) => StartMode::Detached { prompt },
            None => StartMode::Interactive,
        };
        let (read_only, read_write): (Vec<Mount>, Vec<Mount>) =
            setting_mounts(&sandbox).into_iter().partition(|mount| mount.read_only);
        repoint_mount_sources(&id, &read_write)?;
        mirror_read_only_settings(&id, &read_only)?;
        let (_, gateway) = network_subnet_and_gateway(&network_name(&id))?;
        let script = format!(
            "export PATH={CONTAINER_MOUNT_DIR}/{BIN_DIR}:$PATH\n{}{}{}{}",
            clipboard_setup(gateway),
            host_paths_setup(gateway),
            setting_symlink_lines(provider.config_dir_in_container(), &read_only, &read_write),
            provider.startup_script(&mode, session_id)
        );
        std::fs::write(paths::sandbox_dir(&id)?.join(START_SCRIPT), script)?;
        Ok((id, running))
    }

    pub(super) fn stop(&self, id: &str) -> Result<()> {
        let _operation = self.operation.lock().unwrap();
        self.reconcile()?;
        ensure!(self.find(id)?.is_some(), "no sandbox {id}");
        run_container(&["stop", id])?;
        Ok(())
    }

    /// Stop every running sandbox. Their state is kept; the next `run` resumes them.
    /// Refused, stopping nothing, while one is running, unless `force`.
    pub(super) fn stop_all(&self, force: bool) -> Result<()> {
        let _operation = self.operation.lock().unwrap();
        let states = container_states()?;
        let running: Vec<Sandbox> = registry::list()?
            .into_iter()
            .filter(|sandbox| states.get(&sandbox.id).is_some_and(|state| *state == ContainerState::Running))
            .collect();
        if !force && !running.is_empty() {
            let ids: Vec<&str> = running.iter().map(|sandbox| sandbox.id.as_str()).collect();
            bail!(
                "running: {}. Nothing stopped; --force stops them, losing their work in progress",
                ids.join(", ")
            );
        }
        for sandbox in &running {
            run_container(&["stop", &sandbox.id])?;
        }
        Ok(())
    }

    /// Stop if running, then remove its container, network, credentials, files, registry entry.
    pub(super) fn rm(&self, id: &str) -> Result<()> {
        let _operation = self.operation.lock().unwrap();
        self.reconcile()?;
        let sandbox = self.find(id)?.ok_or_else(|| anyhow!("no sandbox {id}"))?;
        let _ = run_container(&["stop", id]);
        run_container(&["rm", id])?;
        self.remove_all_but_container(&sandbox)
    }

    pub(super) fn prune(&self) -> Result<()> {
        let stopped: Vec<String> = {
            let _operation = self.operation.lock().unwrap();
            self.reconcile()?;
            let states = container_states()?;
            registry::list()?
                .into_iter()
                .filter(|sandbox| states.get(&sandbox.id).is_none_or(|state| *state != ContainerState::Running))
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
                state: states.get(&sandbox.id).copied().unwrap_or_default(),
                id: sandbox.id,
                agent: sandbox.agent,
                created: sandbox.created,
                workspace: sandbox.workspace,
                read_only: sandbox.read_only,
                config_home: sandbox.config_home,
            })
            .collect())
    }

    pub(super) fn any_running(&self) -> Result<bool> {
        let states = container_states()?;
        Ok(registry::list()?
            .iter()
            .any(|sandbox| states.get(&sandbox.id).is_some_and(|state| *state == ContainerState::Running)))
    }

    fn find(&self, id: &str) -> Result<Option<Sandbox>> {
        Ok(registry::list()?.into_iter().find(|sandbox| sandbox.id == id))
    }

    /// Network, files, container, registry entry. Undone if any step fails.
    fn create(
        &self,
        id: &str,
        agent: &str,
        provider: &dyn agent::AgentProvider,
        workspace: &Workspace,
    ) -> Result<Sandbox> {
        let image = provider.image();
        let network = network_name(id);
        run_container(&["network", "create", "--internal", &network])?;
        let created = (|| {
            let (_, gateway) = network_subnet_and_gateway(&network)?;
            write_ca_and_helpers(id, self.egress.ca_cert_pem())?;
            let sandbox = Sandbox {
                id: id.to_owned(),
                agent: agent.to_owned(),
                image: image.to_owned(),
                created: chrono::Utc::now(),
                session_id: provider.new_session_id(),
                workspace: workspace.path.clone(),
                read_only: workspace.read_only,
                config_home: workspace.config_home.clone(),
            };
            std::fs::create_dir_all(paths::read_only_mirror_dir(id)?)?;
            let read_write: Vec<Mount> =
                setting_mounts(&sandbox).into_iter().filter(|mount| !mount.read_only).collect();
            repoint_mount_sources(id, &read_write)?;
            create_container(id, &network, gateway, image, workspace, &read_write)?;
            registry::add(sandbox.clone())?;
            Ok(sandbox)
        })();
        if created.is_err() {
            let _ = run_container(&["rm", id]);
            let _ = run_container(&["network", "delete", &network]);
            let _ = std::fs::remove_dir_all(paths::sandbox_dir(id)?);
            let _ = std::fs::remove_dir_all(paths::read_only_mirror_dir(id)?);
            let _ = std::fs::remove_dir_all(paths::mount_sources_dir(id)?);
        }
        created
    }

    /// Give `id` a proxy route through `provider`: its credential is this run's.
    fn add_route(&self, id: &str, provider: Arc<dyn agent::AgentProvider>) -> Result<()> {
        let (subnet, _) = network_subnet_and_gateway(&network_name(id))?;
        self.egress.remove(id);
        self.egress.add(id, subnet, vec![provider])
    }

    /// Drop every registry entry whose container is gone (e.g. `container rm` by hand).
    fn reconcile(&self) -> Result<()> {
        let states = container_states()?;
        for sandbox in registry::list()? {
            if !states.contains_key(&sandbox.id) {
                self.remove_all_but_container(&sandbox)?;
            }
        }
        Ok(())
    }

    /// Everything of `sandbox` but its container.
    fn remove_all_but_container(&self, sandbox: &Sandbox) -> Result<()> {
        self.egress.remove(&sandbox.id);
        // Refused while a container refers to it: the container goes first.
        let _ = run_container(&["network", "delete", &network_name(&sandbox.id)]);
        if let Some(provider) = agent::get(&sandbox.agent, None) {
            Egress::delete_credential(&sandbox.id, provider.as_ref())?;
        }
        let _ = std::fs::remove_dir_all(paths::sandbox_dir(&sandbox.id)?);
        let _ = std::fs::remove_dir_all(paths::read_only_mirror_dir(&sandbox.id)?);
        let _ = std::fs::remove_dir_all(paths::mount_sources_dir(&sandbox.id)?);
        registry::remove(&sandbox.id)
    }
}

/// The CA and the open-url helper in the sandbox's mounted dir.
fn write_ca_and_helpers(id: &str, ca_pem: &str) -> Result<()> {
    let dir = paths::sandbox_dir(id)?;
    let bin = dir.join(BIN_DIR);
    std::fs::create_dir_all(&bin)?;
    std::fs::write(dir.join(CA_CERT), ca_pem)?;
    for (file, content) in [
        (OPEN_URL_HELPER_FILE, OPEN_URL_HELPER),
        (CLIPBOARD_HELPER_FILE, CLIPBOARD_HELPER),
        (HOST_PATHS_HOOK_FILE, HOST_PATHS_HOOK),
    ] {
        std::fs::write(bin.join(file), content)?;
        std::fs::set_permissions(bin.join(file), Permissions::from_mode(0o755))?;
    }
    for tool in CLIPBOARD_TOOLS {
        let link = bin.join(tool);
        let _ = std::fs::remove_file(&link);
        symlink(CLIPBOARD_HELPER_FILE, link)?;
    }
    Ok(())
}

/// The container, created once: agent as its main process via `start.sh`, rewritten each run.
fn create_container(
    id: &str,
    network: &str,
    gateway: Ipv4Addr,
    image: &str,
    workspace: &Workspace,
    read_write: &[Mount],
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
        format!("NODE_EXTRA_CA_CERTS={CONTAINER_MOUNT_DIR}/{CA_CERT}"),
        format!("BROWSER={CONTAINER_MOUNT_DIR}/{BIN_DIR}/{OPEN_URL_HELPER_FILE}"),
        format!("CONTAINER_SANDBOX_OPEN_URL=http://{gateway}:{OPEN_URL_PORT}"),
    ];
    let start = format!("{CONTAINER_MOUNT_DIR}/{START_SCRIPT}");
    let mut args = vec!["create", "-t", "-i", "--name", id, "--network", network];
    args.extend(["--cap-drop", "NET_RAW", "-v", &mount]);
    args.extend(["--mount", &workspace_mount, "-w", &path]);
    // Both symlinked into the agent's config dir by `start.sh`.
    // Read-only settings: one mirror folder.
    // Read-write settings: each through its mount source, repointed before each start.
    let mut volumes = vec![format!(
        "{}:{CONTAINER_READ_ONLY_SETTINGS_DIR}:ro",
        paths::read_only_mirror_dir(id)?.display()
    )];
    for mount in read_write {
        let source = mount_source_path(id, &mount.in_config_dir)?;
        let target = Path::new(CONTAINER_READ_WRITE_SETTINGS_DIR).join(&mount.in_config_dir);
        volumes.push(format!("{}:{}", source.display(), target.display()));
    }
    for volume in &volumes {
        // `-v` separates its fields with colons.
        ensure!(volume.matches(':').count() <= 2, "path can't contain a colon: {volume}");
    }
    for volume in &volumes {
        args.extend(["-v", volume]);
    }
    for variable in &env {
        args.extend(["-e", variable]);
    }
    args.extend(["--entrypoint", "sh", image, &start]);
    run_container(&args)?;
    Ok(())
}

/// The settings of `sandbox`'s config home to share; none for one made before it was kept.
fn setting_mounts(sandbox: &Sandbox) -> Vec<Mount> {
    match agent::get(&sandbox.agent, None) {
        Some(provider) if !sandbox.config_home.as_os_str().is_empty() => {
            provider.setting_mounts(&sandbox.config_home, &sandbox.workspace)
        }
        _ => Vec::new(),
    }
}

/// Point sandbox `id`'s mount sources (symlinks) at `read_write`'s host folders (created if missing).
/// The container mounts the sources, and resolves them at every start (tested).
fn repoint_mount_sources(id: &str, read_write: &[Mount]) -> Result<()> {
    for mount in read_write {
        ensure!(
            mount.host.is_dir() || !mount.host.exists(),
            "read-write setting {} must be a folder",
            mount.host.display()
        );
        std::fs::create_dir_all(&mount.host)?;
        let source = mount_source_path(id, &mount.in_config_dir)?;
        if let Some(parent) = source.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Made aside, then renamed over the old one.
        let staging = source.with_file_name(".repointing");
        let _ = std::fs::remove_file(&staging);
        symlink(&mount.host, &staging)?;
        std::fs::rename(&staging, &source)?;
    }
    Ok(())
}

/// Where the mount source for `in_config_dir` lives on the host: under `mount_sources_dir`.
fn mount_source_path(id: &str, in_config_dir: &Path) -> Result<PathBuf> {
    Ok(paths::mount_sources_dir(id)?.join(in_config_dir))
}

/// Mirror sandbox `id`'s read-only settings from the host.
fn mirror_read_only_settings(id: &str, read_only: &[Mount]) -> Result<()> {
    std::fs::create_dir_all(paths::read_only_mirror_dir(id)?)?;
    for mount in read_only {
        mirror::sync(&mount.host, &read_only_mirror_path(id, &mount.in_config_dir)?)?;
    }
    Ok(())
}

/// Where the mirror of `in_config_dir` lives on the host: under the mirror dir.
fn read_only_mirror_path(id: &str, in_config_dir: &Path) -> Result<PathBuf> {
    Ok(paths::read_only_mirror_dir(id)?.join(in_config_dir))
}

/// Shell lines giving the agent the Mac's clipboard (images in, text out), for both ways agents read it:
/// - running `xclip` / `wl-paste` (Claude): the helpers in `bin/`, pointed at the daemon
/// - natively over Wayland (`arboard`): Docker's `clipboard-bridge`, if the image has it
fn clipboard_setup(gateway: Ipv4Addr) -> String {
    let url = format!("http://{gateway}:{CLIPBOARD_PORT}");
    // Both read by `clipboard-bridge` and by `CLIPBOARD_HELPER`.
    format!(
        "export CLIPBOARD_BRIDGE_PROXY_URL={url}{CLIPBOARD_READ_PATH} CLIPBOARD_BRIDGE_WRITE_PROXY_URL={url}{CLIPBOARD_WRITE_PATH}\n\
         export XDG_RUNTIME_DIR=/tmp/xdg-runtime WAYLAND_DISPLAY=wayland-0\n\
         mkdir -p -m 700 \"$XDG_RUNTIME_DIR\"\n\
         if command -v clipboard-bridge >/dev/null; then clipboard-bridge >/dev/null 2>&1 & fi\n"
    )
}

/// Shell lines telling the agent's prompt hook where it is and where to ask.
fn host_paths_setup(gateway: Ipv4Addr) -> String {
    format!(
        "export CONTAINER_SANDBOX_HOST_PATHS=http://{gateway}:{HOST_PATHS_PORT}/host-paths\n\
         export CONTAINER_SANDBOX_HOST_PATHS_HOOK={CONTAINER_MOUNT_DIR}/{BIN_DIR}/{HOST_PATHS_HOOK_FILE}\n"
    )
}

/// Shell lines symlinking each setting into the agent's config dir (`config_dir`, a shell
/// expression resolved in the container), from where it's mounted: the read-only mirror, or the
/// read-write mount. A read-only one missing on the host yet is symlinked too: it appears once the
/// host has it. A real file or folder already at the path is left alone.
fn setting_symlink_lines(config_dir: &str, read_only: &[Mount], read_write: &[Mount]) -> String {
    let mut lines = format!("config_dir=\"{config_dir}\"\n");
    let mounted = [(CONTAINER_READ_ONLY_SETTINGS_DIR, read_only), (CONTAINER_READ_WRITE_SETTINGS_DIR, read_write)];
    for (mount_dir, mounts) in mounted {
        for mount in mounts {
            let target = Path::new(mount_dir).join(&mount.in_config_dir).display().to_string();
            let link = format!("\"$config_dir\"/{}", quote(&mount.in_config_dir.display().to_string()));
            let parent = mount.in_config_dir.parent().unwrap_or(Path::new("")).display().to_string();
            lines.push_str(&format!(
                "mkdir -p \"$config_dir\"/{parent} && {{ [ -L {link} ] || [ ! -e {link} ]; }} && ln -sfn {target} {link}\n",
                parent = quote(&parent),
                target = quote(&target),
            ));
        }
    }
    lines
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

/// Every container's state, by id.
fn container_states() -> Result<HashMap<String, ContainerState>> {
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
