//! Setting a sandbox up for a run: creating it (network, folders, container, registry entry),
//! recreating its container when gone, its settings, and its scripts. A sandbox owns its container,
//! network and folders.

use std::os::unix::fs::symlink;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, ensure};
use serde::Deserialize;

use super::container::{ContainerState, container_image, container_states, network_name, run_container};
use super::registry::{self, Sandbox};
use super::{lock, mirror};
use crate::agent::{self, AgentProvider, Mount, StartMode};
use crate::egress::{PROXY_PORT, Subnet};
use crate::paths;
use crate::shell::quote;

/// Where `paths::sandbox_dir(id)` appears in the container.
const CONTAINER_MOUNT_DIR: &str = "/mnt/container-sandbox";
/// In `paths::sandbox_dir(id)`, so also under `CONTAINER_MOUNT_DIR`: the container's entrypoint.
/// Sets up the container, then runs `AGENT_SCRIPT` and reports its exit.
const START_SCRIPT: &str = "start.sh";
/// In `paths::sandbox_dir(id)`: the agent's own script (`AgentProvider::startup_script`).
const AGENT_SCRIPT: &str = "agent.sh";
/// In `paths::sandbox_dir(id)`: the egress proxy's CA, trusted by the agent.
const CA_CERT: &str = "ca.pem";
/// In `paths::sandbox_dir(id)`: the host listeners' helpers, first on the agent's `PATH`.
const BIN_DIR: &str = "bin";
/// Where `paths::read_only_mirror_dir(id)` appears in the container, read-only.
const CONTAINER_READ_ONLY_SETTINGS_DIR: &str = "/mnt/container-sandbox-settings";
/// Where each read-write setting's mount source appears in the container, at its path in the config dir.
const CONTAINER_READ_WRITE_SETTINGS_DIR: &str = "/mnt/container-sandbox-read-write-settings";

/// The host directory mounted into a sandbox, at the same path; its parents are empty placeholders.
/// With the agent's host config dir, whose settings are shared alongside it.
pub(crate) struct Workspace {
    pub(crate) path: PathBuf,
    pub(crate) read_only: bool,
    pub(crate) config_home: PathBuf,
}

/// What the host provides inside every sandbox (the daemon's host listeners): passed in, so the
/// sandbox doesn't depend on the daemon.
pub(crate) trait HostServices {
    /// Write the helpers into the sandbox's `bin` dir, `bin` on the host.
    fn write_helpers(&self, bin: &Path) -> Result<()>;
    /// The container's environment, set at `container create`. `bin_in_container`: `bin` there.
    fn container_env(&self, gateway: Ipv4Addr, bin_in_container: &str) -> Vec<String>;
    /// `start.sh` lines, run before the agent at every start.
    fn start_script_lines(&self, gateway: Ipv4Addr, bin_in_container: &str) -> String;
    /// The end of `start.sh`: run `agent_script` (in the container) and report its exit.
    fn run_agent_lines(&self, agent_script: &str) -> String;
}

/// A sandbox ready for `container start`.
pub(crate) struct Prepared {
    pub(crate) name: String,
    pub(crate) container_id: String,
    /// Already running (a detached task): this prepared no start.
    pub(crate) running: bool,
    /// Its network's subnet, for its proxy route.
    pub(crate) subnet: Subnet,
}

/// Create sandbox `name` (or a new uuid) if missing, its container if missing, and write its
/// scripts for this run, for `provider` (this run's credential). `ca_pem`: the proxy's CA.
pub(crate) fn prepare(
    name: Option<String>,
    agent: &str,
    provider: &dyn AgentProvider,
    detach: Option<&str>,
    workspace: &Workspace,
    ca_pem: &str,
    services: &dyn HostServices,
) -> Result<Prepared> {
    let name = name.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let lock = lock::lock(&name)?;
    let (mut sandbox, created) = match registry::find(&name)? {
        Some(sandbox) => {
            ensure!(sandbox.agent == agent, "sandbox {name} runs {}, not {agent}", sandbox.agent);
            // Mounts are fixed when the container is created.
            ensure!(
                sandbox.workspace == workspace.path,
                "sandbox {name} is for {}, not {}",
                sandbox.workspace.display(),
                workspace.path.display()
            );
            ensure!(
                sandbox.read_only == workspace.read_only,
                "sandbox {name} mounts its workspace {}",
                if sandbox.read_only { "read-only (--ro)" } else { "read-write (no --ro)" }
            );
            (sandbox, false)
        }
        None => match create(&name, agent, provider, workspace, ca_pem, services) {
            Ok(sandbox) => (sandbox, true),
            // Nothing of it was recorded: neither is its lock.
            Err(error) => {
                let _ = lock.delete_file();
                return Err(error);
            }
        },
    };
    if sandbox.config_home != workspace.config_home {
        // The CLI chose to switch: the last session lives under the old home, so it isn't
        // found under the new one, and a new session starts.
        sandbox.config_home = workspace.config_home.clone();
        registry::add(sandbox.clone())?;
        // The old home's settings must not linger in the mirror.
        let _ = std::fs::remove_dir_all(paths::read_only_mirror_dir(&name)?);
    }
    if !created {
        ensure_network(&name)?;
        ensure_container(&mut sandbox, provider.image(), ca_pem, services)?;
    }
    let running = container_states()?.get(&sandbox.container_id) == Some(&ContainerState::Running);
    if detach.is_some() {
        ensure!(!running, "sandbox {name} is running");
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
    let mode = match detach {
        Some(prompt) => StartMode::Detached { prompt },
        None => StartMode::Interactive,
    };
    let (read_only, read_write): (Vec<Mount>, Vec<Mount>) =
        setting_mounts(&sandbox).into_iter().partition(|mount| mount.read_only);
    repoint_mount_sources(&name, &read_write)?;
    mirror_read_only_settings(&name, &read_only)?;
    let (subnet, gateway) = network_subnet_and_gateway(&network_name(&name))?;
    let bin = bin_dir_in_container();
    let dir = paths::sandbox_dir(&name)?;
    std::fs::write(dir.join(AGENT_SCRIPT), provider.startup_script(&mode, &sandbox.session_id))?;
    let start_script = format!(
        "export PATH={bin}:$PATH\n{}{}{}",
        services.start_script_lines(gateway, &bin),
        setting_symlink_lines(provider.config_dir_in_container(), &read_only, &read_write),
        services.run_agent_lines(&format!("{CONTAINER_MOUNT_DIR}/{AGENT_SCRIPT}"))
    );
    std::fs::write(dir.join(START_SCRIPT), start_script)?;
    Ok(Prepared { name, container_id: sandbox.container_id, running, subnet })
}

/// Give every sandbox `ca_pem` (a new daemon's proxy CA) and the current helpers.
pub(crate) fn refresh_ca_and_helpers(ca_pem: &str, services: &dyn HostServices) -> Result<()> {
    for sandbox in registry::list()? {
        write_ca_and_helpers(&sandbox.name, ca_pem, services)?;
    }
    Ok(())
}

/// Bring every sandbox's mirror up to date with the read-only settings of its config home.
pub(crate) fn mirror_all_read_only_settings() {
    let Ok(sandboxes) = registry::list() else { return };
    for sandbox in sandboxes {
        let read_only: Vec<Mount> =
            setting_mounts(&sandbox).into_iter().filter(|mount| mount.read_only).collect();
        if let Err(error) = mirror_read_only_settings(&sandbox.name, &read_only) {
            eprintln!("settings sync for {} failed: {error:#}", sandbox.name);
        }
    }
}

/// A new sandbox: network, files, container, registry entry. Undone if any step fails: nothing
/// is recorded.
fn create(
    name: &str,
    agent: &str,
    provider: &dyn AgentProvider,
    workspace: &Workspace,
    ca_pem: &str,
    services: &dyn HostServices,
) -> Result<Sandbox> {
    let network = network_name(name);
    run_container(&["network", "create", "--internal", &network])?;
    let sandbox = Sandbox {
        name: name.to_owned(),
        agent: agent.to_owned(),
        container_id: uuid::Uuid::new_v4().to_string(),
        created: chrono::Utc::now(),
        session_id: provider.new_session_id(),
        workspace: workspace.path.clone(),
        read_only: workspace.read_only,
        config_home: workspace.config_home.clone(),
    };
    let created = (|| {
        write_ca_and_helpers(name, ca_pem, services)?;
        std::fs::create_dir_all(paths::read_only_mirror_dir(name)?)?;
        create_container(&sandbox, provider.image(), services)?;
        registry::add(sandbox.clone())
    })();
    if let Err(error) = created {
        let _ = run_container(&["rm", &sandbox.container_id]);
        let _ = run_container(&["network", "delete", &network]);
        let _ = std::fs::remove_dir_all(paths::sandbox_dir(name)?);
        let _ = std::fs::remove_dir_all(paths::read_only_mirror_dir(name)?);
        let _ = std::fs::remove_dir_all(paths::mount_sources_dir(name)?);
        return Err(error);
    }
    Ok(sandbox)
}

/// An existing sandbox's container, as it must be for this run. The container belongs to the
/// sandbox: recreated if it's gone, under a new id if its id is taken by another image's
/// container. A failure leaves the sandbox as it was, recorded.
fn ensure_container(
    sandbox: &mut Sandbox,
    image: &str,
    ca_pem: &str,
    services: &dyn HostServices,
) -> Result<()> {
    match container_image(&sandbox.container_id)? {
        Some(reference) if reference == image => return Ok(()),
        Some(_) => sandbox.container_id = uuid::Uuid::new_v4().to_string(),
        None => {}
    }
    write_ca_and_helpers(&sandbox.name, ca_pem, services)?;
    if let Err(error) = create_container(sandbox, image, services) {
        let _ = run_container(&["rm", &sandbox.container_id]);
        return Err(error);
    }
    registry::add(sandbox.clone())
}

/// The CA and the host's helpers in the sandbox's mounted dir.
fn write_ca_and_helpers(name: &str, ca_pem: &str, services: &dyn HostServices) -> Result<()> {
    let dir = paths::sandbox_dir(name)?;
    let bin = dir.join(BIN_DIR);
    std::fs::create_dir_all(&bin)?;
    std::fs::write(dir.join(CA_CERT), ca_pem)?;
    services.write_helpers(&bin)?;
    Ok(())
}

/// `sandbox`'s container, from its record: agent as its main process via `start.sh`, rewritten
/// each run. Its network must exist.
fn create_container(sandbox: &Sandbox, image: &str, services: &dyn HostServices) -> Result<()> {
    let name = &sandbox.name;
    let network = network_name(name);
    let (_, gateway) = network_subnet_and_gateway(&network)?;
    let read_write: Vec<Mount> =
        setting_mounts(sandbox).into_iter().filter(|mount| !mount.read_only).collect();
    repoint_mount_sources(name, &read_write)?;
    let mount = format!("{}:{CONTAINER_MOUNT_DIR}", paths::sandbox_dir(name)?.display());
    let path = sandbox.workspace.display().to_string();
    // `--mount` separates its fields with commas.
    ensure!(!path.contains(','), "workspace path can't contain a comma: {path}");
    let mut workspace_mount = format!("type=virtiofs,source={path},target={path}");
    if sandbox.read_only {
        workspace_mount.push_str(",readonly");
    }
    let proxy = format!("http://{gateway}:{PROXY_PORT}");
    let env = [
        format!("HTTPS_PROXY={proxy}"),
        format!("HTTP_PROXY={proxy}"),
        format!("https_proxy={proxy}"),
        format!("http_proxy={proxy}"),
        format!("NODE_EXTRA_CA_CERTS={CONTAINER_MOUNT_DIR}/{CA_CERT}"),
    ];
    let env = [env.to_vec(), services.container_env(gateway, &bin_dir_in_container())].concat();
    let start = format!("{CONTAINER_MOUNT_DIR}/{START_SCRIPT}");
    let mut args = vec!["create", "-t", "-i", "--name", &sandbox.container_id, "--network", &network];
    args.extend(["--cap-drop", "NET_RAW", "-v", &mount]);
    args.extend(["--mount", &workspace_mount, "-w", &path]);
    // Both symlinked into the agent's config dir by `start.sh`.
    // Read-only settings: one mirror folder.
    // Read-write settings: each through its mount source, repointed before each start.
    let mut volumes = vec![format!(
        "{}:{CONTAINER_READ_ONLY_SETTINGS_DIR}:ro",
        paths::read_only_mirror_dir(name)?.display()
    )];
    for mount in &read_write {
        let source = mount_source_path(name, &mount.in_config_dir)?;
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

/// Point sandbox `name`'s mount sources (symlinks) at `read_write`'s host folders (created if missing).
/// The container mounts the sources, and resolves them at every start (tested).
fn repoint_mount_sources(name: &str, read_write: &[Mount]) -> Result<()> {
    for mount in read_write {
        ensure!(
            mount.host.is_dir() || !mount.host.exists(),
            "read-write setting {} must be a folder",
            mount.host.display()
        );
        std::fs::create_dir_all(&mount.host)?;
        let source = mount_source_path(name, &mount.in_config_dir)?;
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
fn mount_source_path(name: &str, in_config_dir: &Path) -> Result<PathBuf> {
    Ok(paths::mount_sources_dir(name)?.join(in_config_dir))
}

/// Mirror sandbox `name`'s read-only settings from the host.
fn mirror_read_only_settings(name: &str, read_only: &[Mount]) -> Result<()> {
    std::fs::create_dir_all(paths::read_only_mirror_dir(name)?)?;
    for mount in read_only {
        mirror::sync(&mount.host, &read_only_mirror_path(name, &mount.in_config_dir)?)?;
    }
    Ok(())
}

/// Where the mirror of `in_config_dir` lives on the host: under the mirror dir.
fn read_only_mirror_path(name: &str, in_config_dir: &Path) -> Result<PathBuf> {
    Ok(paths::read_only_mirror_dir(name)?.join(in_config_dir))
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

/// `BIN_DIR`, as the container sees it.
fn bin_dir_in_container() -> String {
    format!("{CONTAINER_MOUNT_DIR}/{BIN_DIR}")
}

/// Sandbox `name`'s network, created if it's gone: it belongs to the sandbox, like its container.
fn ensure_network(name: &str) -> Result<()> {
    let network = network_name(name);
    if network_subnet_and_gateway(&network).is_err() {
        run_container(&["network", "create", "--internal", &network])?;
    }
    Ok(())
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
