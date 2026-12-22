//! Setting a sandbox up for a run. The CLI creates it (network, folders, container, registry entry),
//! or recreates its network and container when gone (`ensure_created`), and rebuilds it (`update`):
//! creating a container may need its image downloaded, and the download shows in the user's terminal. The daemon then
//! writes what each run needs: the proxy's CA, the helpers, the settings, the scripts (`prepare`).
//! A sandbox owns its container, network and folders.

use std::ffi::OsString;
use std::os::unix::fs::symlink;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;

use super::container::{
    ContainerState, container_image, container_states, network_name, run_container, run_container_showing_messages,
};
use super::Sandbox;
use super::registry;
use super::{PortMapping, Volume, lock, mirror};
use crate::agent::{self, AgentProvider, Mount, Sharing, StartMode};
use super::NetworkPolicy;
use crate::daemon::{EGRESS_PROXY_PORT, Subnet};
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
/// Where the sandbox's own config folder (`agent_config_dir`) appears in the container, read-write:
/// the agent's config dir links to it. The shared settings are linked into it by the daemon.
const CONTAINER_CONFIG_DIR: &str = "/mnt/container-sandbox-config";

/// The host directory mounted into a sandbox, at the same path; its parents are empty placeholders.
/// With the agent's host config dir, whose settings are shared alongside it.
pub(crate) struct Workspace {
    pub(crate) path: PathBuf,
    pub(crate) read_only: bool,
    pub(crate) config_home: PathBuf,
}

/// What the host provides inside every sandbox: the daemon's host listeners' side of its container
/// (`daemon::HostListeners`).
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
    pub(crate) container_id: String,
    /// Already running (a detached task): this prepared no start.
    pub(crate) running: bool,
    /// Its network's subnet, for its proxy route.
    pub(crate) subnet: Subnet,
    /// Its published ports, for this run.
    pub(crate) ports: Vec<PortMapping>,
    /// Its network policy, for this run's proxy route.
    pub(crate) network: NetworkPolicy,
    /// Removed when this run's agent exits by itself (`run --rm`).
    pub(crate) remove_after_run: bool,
}

/// Sandbox `name` as a run needs it, by the CLI: created if missing, with `ports`, `volumes`,
/// `network` and the workspace's access (they count only then); an existing one's network and
/// container created again if gone. `services`: the host listeners' side of its container.
pub(crate) fn ensure_created(
    name: &str,
    agent: &str,
    ports: &[PortMapping],
    volumes: &[Volume],
    network: &NetworkPolicy,
    workspace: &Workspace,
    services: &dyn HostServices,
) -> Result<()> {
    let provider = agent::get(agent, None).with_context(|| format!("unsupported agent: {agent}"))?;
    let lock = lock::acquire(name)?;
    match registry::find(name)? {
        Some(mut sandbox) => {
            ensure!(sandbox.agent == agent, "sandbox {name} runs {}, not {agent}", sandbox.agent);
            // Mounts are fixed when the container is created.
            ensure!(
                sandbox.workspace == workspace.path,
                "sandbox {name} is for {}, not {}",
                sandbox.workspace.display(),
                workspace.path.display()
            );
            // `--ro`, ports, volumes and the network policy count only when it's created: its own
            // are used (the CLI warns).
            ensure_network(name)?;
            ensure_container(&mut sandbox, provider.image(), services)
        }
        None => match create(name, agent, provider.as_ref(), ports, volumes, network, workspace, services) {
            Ok(()) => Ok(()),
            // Nothing of it was recorded: neither is its lock.
            Err(error) => {
                let _ = lock.delete_file();
                Err(error)
            }
        },
    }
}

/// Write sandbox `name`'s files for this run, by the daemon: the proxy's CA (`ca_pem`, this daemon's),
/// the helpers, the settings, and its scripts for `provider` (this run's credential). The CLI created
/// it first (`ensure_created`). `config_home`: the agent's host config dir, chosen by the CLI.
pub(crate) fn prepare(
    name: &str,
    provider: &dyn AgentProvider,
    detach_task: Option<&str>,
    remove_after_run: bool,
    config_home: &Path,
    ca_pem: &str,
    services: &dyn HostServices,
) -> Result<Prepared> {
    let _sandbox_lock = lock::acquire(name)?;
    let mut sandbox = registry::find(name)?.ok_or_else(|| anyhow!("no sandbox {name}"))?;
    if sandbox.config_home != config_home {
        // The CLI chose to switch: the last session lives under the old home, so it isn't
        // found under the new one, and a new session starts.
        sandbox.config_home = config_home.to_owned();
        registry::add(sandbox.clone())?;
        // The old home's settings must not linger in the mirror.
        let _ = std::fs::remove_dir_all(paths::read_only_mirror_dir(name)?);
    }
    let running = container_states()?.get(&sandbox.container_id) == Some(&ContainerState::Running);
    if detach_task.is_some() {
        ensure!(!running, "sandbox {name} is running");
    }
    // For the run this prepares; a running one keeps its own run's.
    if !running && sandbox.remove_after_run != remove_after_run {
        sandbox.remove_after_run = remove_after_run;
        registry::add(sandbox.clone())?;
    }
    // A run resumes the sandbox's last session, attached or detached, whatever mode that ran
    // in, if it's there to resume (a task that failed early wrote none; it may have been deleted;
    // a new sandbox has none yet). Otherwise a new one, with a known id kept as the sandbox's last session.
    if !provider.session_exists(&sandbox.config_home, &sandbox.workspace, &sandbox.session_id) {
        sandbox.session_id = provider.new_session_id();
        registry::add(sandbox.clone())?;
    }
    let mode = match detach_task {
        Some(prompt) => StartMode::Detached { prompt },
        None => StartMode::Interactive,
    };
    // Every run: this daemon's CA, which the agent reads at each start.
    write_ca_and_helpers(name, ca_pem, services)?;
    // Linked before the agent starts: it creates some of these folders (`plugins`, `projects`) if
    // missing, and a real one would win over the link (tested).
    sync_host_agent_config(&sandbox)?;
    let (subnet, gateway) = network_subnet_and_gateway(&network_name(name))?;
    let bin = bin_dir_in_container();
    let dir = paths::sandbox_dir(name)?;
    let sandbox_settings = match provider.sandbox_settings_file() {
        Some(file) => read_sandbox_settings(&agent_config_dir(&sandbox)?.join(file))?,
        None => None,
    };
    std::fs::write(dir.join(AGENT_SCRIPT), provider.startup_script(&mode, &sandbox.session_id, sandbox_settings.as_ref())?)?;
    let volume_ownership: String = sandbox.volumes.iter().filter_map(Volume::ownership_line).collect();
    let start_script = format!(
        "export PATH={bin}:$PATH\n{volume_ownership}{}{}{}",
        services.start_script_lines(gateway, &bin),
        config_dir_link_lines(provider.config_dir_in_container()),
        services.run_agent_lines(&format!("{CONTAINER_MOUNT_DIR}/{AGENT_SCRIPT}"))
    );
    std::fs::write(dir.join(START_SCRIPT), start_script)?;
    Ok(Prepared {
        container_id: sandbox.container_id,
        running,
        subnet,
        ports: sandbox.ports,
        network: sandbox.network,
        remove_after_run: sandbox.remove_after_run,
    })
}

/// Changes to a sandbox's settings (`update`): each `None` keeps its own.
pub(crate) struct SettingsUpdate {
    pub(crate) read_only: Option<bool>,
    pub(crate) volumes: Option<Vec<Volume>>,
    pub(crate) ports: Option<Vec<PortMapping>>,
    pub(crate) network: Option<NetworkPolicy>,
}

/// Apply `changes` to stopped sandbox `name`, by the CLI. The workspace's access and the volumes are
/// fixed in its container: if they change, the container is rebuilt now, a new one created before
/// the old one is removed, so a failure leaves the sandbox as it was. Ports and the network policy
/// aren't: the next start reads them. Returns whether the container was rebuilt.
pub(crate) fn update(name: &str, changes: SettingsUpdate, services: &dyn HostServices) -> Result<bool> {
    let _sandbox_lock = lock::acquire(name)?;
    let mut sandbox = registry::find(name)?.ok_or_else(|| anyhow!("no sandbox {name}"))?;
    ensure!(
        container_states()?.get(&sandbox.container_id) != Some(&ContainerState::Running),
        "sandbox {name} is running: stop it first, or update it with --force"
    );
    let provider =
        agent::get(&sandbox.agent, None).with_context(|| format!("unsupported agent: {}", sandbox.agent))?;
    let built_in_container = (sandbox.read_only, sandbox.volumes.clone());
    if let Some(read_only) = changes.read_only {
        sandbox.read_only = read_only;
    }
    if let Some(volumes) = changes.volumes {
        for volume in &volumes {
            ensure_target_is_free(&volume.target, &sandbox.workspace)?;
        }
        sandbox.volumes = volumes;
    }
    if let Some(ports) = changes.ports {
        sandbox.ports = ports;
    }
    if let Some(network) = changes.network {
        network.ensure_lists_none_of(provider.intercepted_hosts())?;
        sandbox.network = network;
    }
    let rebuild = (sandbox.read_only, sandbox.volumes.clone()) != built_in_container;
    if rebuild {
        let old_container_id = std::mem::replace(&mut sandbox.container_id, uuid::Uuid::new_v4().to_string());
        ensure_network(name)?;
        if let Err(error) = create_container(&sandbox, provider.image(), services) {
            let _ = run_container(&["rm", &sandbox.container_id]);
            return Err(error);
        }
        if container_image(&old_container_id)?.is_some() {
            run_container_showing_messages(&["rm", &old_container_id])?;
        }
    }
    registry::add(sandbox)?;
    Ok(rebuild)
}

/// The sandbox's own settings at `path` (`AgentProvider::sandbox_settings_file`), if it has any.
fn read_sandbox_settings(path: &Path) -> Result<Option<serde_json::Value>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).with_context(|| format!("{} isn't valid JSON", path.display()))?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// What a sandbox's host agent config sync reads from the Mac, for the daemon's watcher.
pub(crate) struct HostAgentConfigSources {
    /// Its recorded config home.
    pub(crate) home: PathBuf,
    /// The shared files and folders in it that the sync mirrors and links (not the read-write ones).
    pub(crate) shared: Vec<PathBuf>,
    /// Where symlinks in them lead, outside the home: a change there isn't under the home.
    pub(crate) linked: Vec<PathBuf>,
}

/// Sandbox `name`'s `HostAgentConfigSources`, as real paths: FSEvents reports real paths. `None`: no
/// such sandbox.
pub(crate) fn host_agent_config_sources(name: &str) -> Result<Option<HostAgentConfigSources>> {
    let Some(sandbox) = registry::find(name)? else { return Ok(None) };
    let home = sandbox.config_home.canonicalize()?;
    let shared: Vec<PathBuf> = host_agent_config_mounts(&sandbox)
        .into_iter()
        .filter(|mount| mount.sharing != Sharing::ReadWrite)
        .map(|mount| real_path(&mount.host))
        .collect();
    let mut linked = Vec::new();
    for path in &shared {
        collect_links_outside(path, &home, 0, &mut linked);
    }
    linked.sort();
    linked.dedup();
    Ok(Some(HostAgentConfigSources { home, shared, linked }))
}

/// `path` with its symlinks resolved; for a path not there yet, its parent's, with its name.
fn real_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| match (path.parent().map(Path::canonicalize), path.file_name()) {
        (Some(Ok(parent)), Some(name)) => parent.join(name),
        _ => path.to_owned(),
    })
}

/// Add to `linked` the real paths outside `home` that `path` leads to through symlinks, followed
/// like the mirror follows them (`mirror::MAX_DEPTH` against loops).
fn collect_links_outside(path: &Path, home: &Path, depth: usize, linked: &mut Vec<PathBuf>) {
    if depth > mirror::MAX_DEPTH {
        return;
    }
    let Ok(real) = path.canonicalize() else { return };
    if !real.starts_with(home) {
        linked.push(real);
    }
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            collect_links_outside(&entry.path(), home, depth + 1, linked);
        }
    }
}

/// `sync_host_agent_config` under sandbox `name`'s lock, if it still exists then: `rm` may have removed it
/// meanwhile, and syncing would create its folders again.
pub(crate) fn sync_host_agent_config_locked(name: &str) -> Result<()> {
    let sandbox_lock = lock::acquire(name)?;
    match registry::find(name)? {
        Some(sandbox) => sync_host_agent_config(&sandbox),
        // Taking the lock made its lock file again: removed, like `rm` does.
        None => sandbox_lock.delete_file(),
    }
}

/// `sandbox`'s mount sources, mirror and config-folder links, from its config home.
fn sync_host_agent_config(sandbox: &Sandbox) -> Result<()> {
    let mounts = host_agent_config_mounts(sandbox);
    let (read_write, read_only): (Vec<Mount>, Vec<Mount>) =
        mounts.iter().cloned().partition(|mount| mount.sharing == Sharing::ReadWrite);
    repoint_mount_sources(&sandbox.name, &read_write)?;
    mirror_read_only_host_agent_config(&sandbox.name, &read_only)?;
    link_host_agent_config(&agent_config_dir(sandbox)?, &mounts)
}

/// `sandbox`'s own config folder for its agent, on the host: `sandbox-settings/<name>/<agent>/`.
/// Its agent's config dir in the container links to it (`CONTAINER_CONFIG_DIR`).
fn agent_config_dir(sandbox: &Sandbox) -> Result<PathBuf> {
    Ok(paths::sandbox_settings_dir(&sandbox.name)?.join(&sandbox.agent))
}

/// A new sandbox: network, files, container, registry entry. Undone if any step fails: nothing
/// is recorded.
fn create(
    name: &str,
    agent: &str,
    provider: &dyn AgentProvider,
    ports: &[PortMapping],
    volumes: &[Volume],
    network_policy: &NetworkPolicy,
    workspace: &Workspace,
    services: &dyn HostServices,
) -> Result<()> {
    network_policy.ensure_lists_none_of(provider.intercepted_hosts())?;
    let network = network_name(name);
    run_container_showing_messages(&["network", "create", "--internal", &network])?;
    let sandbox = Sandbox {
        name: name.to_owned(),
        agent: agent.to_owned(),
        container_id: uuid::Uuid::new_v4().to_string(),
        created: chrono::Utc::now(),
        session_id: provider.new_session_id(),
        workspace: workspace.path.clone(),
        read_only: workspace.read_only,
        config_home: workspace.config_home.clone(),
        ports: ports.to_vec(),
        volumes: volumes.to_vec(),
        network: network_policy.clone(),
        remove_after_run: false,
    };
    for volume in volumes {
        ensure_target_is_free(&volume.target, &workspace.path)?;
    }
    let created = (|| {
        create_container(&sandbox, provider.image(), services)?;
        registry::add(sandbox.clone())
    })();
    if let Err(error) = created {
        let _ = run_container(&["rm", &sandbox.container_id]);
        let _ = run_container(&["network", "delete", &network]);
        let _ = std::fs::remove_dir_all(paths::sandbox_dir(name)?);
        let _ = std::fs::remove_dir_all(paths::read_only_mirror_dir(name)?);
        let _ = std::fs::remove_dir_all(paths::mount_sources_dir(name)?);
        let _ = std::fs::remove_dir_all(paths::sandbox_settings_dir(name)?);
        return Err(error);
    }
    Ok(())
}

/// An existing sandbox's container, as it must be for this run. The container belongs to the
/// sandbox: recreated if it's gone, under a new id if its id is taken by another image's
/// container. A failure leaves the sandbox as it was, recorded.
fn ensure_container(sandbox: &mut Sandbox, image: &str, services: &dyn HostServices) -> Result<()> {
    match container_image(&sandbox.container_id)? {
        Some(reference) if reference == image => return Ok(()),
        Some(_) => sandbox.container_id = uuid::Uuid::new_v4().to_string(),
        None => {}
    }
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
    let read_write: Vec<Mount> = host_agent_config_mounts(sandbox)
        .into_iter()
        .filter(|mount| mount.sharing == Sharing::ReadWrite)
        .collect();
    repoint_mount_sources(name, &read_write)?;
    let config = agent_config_dir(sandbox)?;
    // Mount sources must exist; filled by each run's `prepare`.
    for dir in [&config, &paths::sandbox_dir(name)?, &paths::read_only_mirror_dir(name)?] {
        std::fs::create_dir_all(dir)?;
    }
    let path = sandbox.workspace.display().to_string();
    let egress_proxy = format!("http://{gateway}:{EGRESS_PROXY_PORT}");
    let env = [
        format!("HTTPS_PROXY={egress_proxy}"),
        format!("HTTP_PROXY={egress_proxy}"),
        format!("https_proxy={egress_proxy}"),
        format!("http_proxy={egress_proxy}"),
        format!("NODE_EXTRA_CA_CERTS={CONTAINER_MOUNT_DIR}/{CA_CERT}"),
    ];
    let env = [env.to_vec(), services.container_env(gateway, &bin_dir_in_container())].concat();
    let start = format!("{CONTAINER_MOUNT_DIR}/{START_SCRIPT}");
    let mut args = vec!["create", "-t", "-i", "--name", &sandbox.container_id, "--network", &network];
    args.extend(["--cap-drop", "NET_RAW", "-w", &path]);
    // Ours: folders, so explicitly `virtiofs`.
    // - the sandbox's folder (scripts, helpers, CA)
    // - the workspace, at the same path
    // - its own config folder, which the agent's config dir links to (`start.sh`), and the shared
    //   settings the daemon links into it: the read-only mirror, and each read-write setting through
    //   its mount source, repointed before each start
    let mut ours = vec![
        folder_mount(&paths::sandbox_dir(name)?, Path::new(CONTAINER_MOUNT_DIR), false)?,
        folder_mount(&sandbox.workspace, &sandbox.workspace, sandbox.read_only)?,
        folder_mount(&config, Path::new(CONTAINER_CONFIG_DIR), false)?,
        folder_mount(&paths::read_only_mirror_dir(name)?, Path::new(CONTAINER_READ_ONLY_SETTINGS_DIR), true)?,
    ];
    for mount in &read_write {
        let source = mount_source_path(name, &mount.in_config_dir)?;
        let target = Path::new(CONTAINER_READ_WRITE_SETTINGS_DIR).join(&mount.in_config_dir);
        ours.push(folder_mount(&source, &target, false)?);
    }
    for mount in &ours {
        args.extend(["--mount", mount]);
    }
    // The user's: `-v`, which infers the type (a file, a folder, a named volume).
    let theirs: Vec<String> = sandbox.volumes.iter().map(Volume::container_argument).collect();
    for volume in &theirs {
        args.extend(["-v", volume]);
    }
    for variable in &env {
        args.extend(["-e", variable]);
    }
    args.extend(["--entrypoint", "sh", image, &start]);
    // Its messages shown: on a terminal, they include downloading the image if it isn't on this Mac.
    run_container_showing_messages(&args)
}

/// A `--mount` of folder `source` at `target`.
fn folder_mount(source: &Path, target: &Path, read_only: bool) -> Result<String> {
    let (source, target) = (source.display().to_string(), target.display().to_string());
    // `--mount` separates its fields with commas.
    ensure!(!source.contains(','), "path can't contain a comma: {source}");
    let mode = if read_only { ",readonly" } else { "" };
    Ok(format!("type=virtiofs,source={source},target={target}{mode}"))
}

/// Refuse a target the sandbox uses itself: its own mounts, or the workspace (either inside the other).
fn ensure_target_is_free(target: &Path, workspace: &Path) -> Result<()> {
    let ours = target.to_str().is_some_and(|target| target.starts_with("/mnt/container-sandbox"));
    let overlaps = target.starts_with(workspace) || workspace.starts_with(target);
    ensure!(
        !ours && !overlaps,
        "volume target {} is used by the sandbox itself (its mounts under /mnt, or the workspace)",
        target.display()
    );
    Ok(())
}

/// The settings of `sandbox`'s config home to share.
fn host_agent_config_mounts(sandbox: &Sandbox) -> Vec<Mount> {
    match agent::get(&sandbox.agent, None) {
        Some(provider) => provider.host_agent_config_mounts(&sandbox.config_home, &sandbox.workspace),
        None => Vec::new(),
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
fn mirror_read_only_host_agent_config(name: &str, read_only: &[Mount]) -> Result<()> {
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

/// Shell lines making the agent's config dir (`config_dir`, a shell expression resolved in the
/// container) a link to the sandbox's own config folder. The image's own folder, there at the first
/// start, is moved in without overwriting, then replaced by the link (tested: no warning, the
/// image's `~/.claude.json` still used).
fn config_dir_link_lines(config_dir: &str) -> String {
    let mount = quote(CONTAINER_CONFIG_DIR);
    format!(
        "config_dir=\"{config_dir}\"\n\
         if [ -d \"$config_dir\" ] && [ ! -L \"$config_dir\" ]; then cp -Rn \"$config_dir\"/. {mount}/ && rm -rf \"$config_dir\"; fi\n\
         mkdir -p \"$(dirname \"$config_dir\")\" && ln -sfn {mount} \"$config_dir\"\n"
    )
}

/// Link `mounts` into the sandbox's own config folder `config` (on the host; mounted in the
/// container). The links point at container paths, so they resolve only there. Never replaces a
/// real file or folder, nor a link of the sandbox's own: those win.
fn link_host_agent_config(config: &Path, mounts: &[Mount]) -> Result<()> {
    std::fs::create_dir_all(config)?;
    for mount in mounts {
        let link = config.join(&mount.in_config_dir);
        match mount.sharing {
            Sharing::ReadOnly => {
                place_link(&link, &Path::new(CONTAINER_READ_ONLY_SETTINGS_DIR).join(&mount.in_config_dir))?
            }
            Sharing::ReadWrite => {
                if let Some(parent) = link.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                place_link(&link, &Path::new(CONTAINER_READ_WRITE_SETTINGS_DIR).join(&mount.in_config_dir))?
            }
            Sharing::ReadOnlyPerFile => link_per_file(&link, mount)?,
        }
    }
    Ok(())
}

/// Link each file (or folder) in `mount`'s host folder into `folder`, and drop the links to ones gone from the host.
fn link_per_file(folder: &Path, mount: &Mount) -> Result<()> {
    match folder.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        // A file of the sandbox's own.
        Ok(metadata) if !metadata.is_symlink() => return Ok(()),
        Ok(_) if !is_ours(&std::fs::read_link(folder)?) => return Ok(()),
        _ => {
            let _ = std::fs::remove_file(folder);
            std::fs::create_dir_all(folder)?;
        }
    }
    let mirrored = Path::new(CONTAINER_READ_ONLY_SETTINGS_DIR).join(&mount.in_config_dir);
    let entries: Vec<OsString> = match std::fs::read_dir(&mount.host) {
        Ok(entries) => entries.flatten().map(|entry| entry.file_name()).collect(),
        Err(_) => Vec::new(),
    };
    for entry in &entries {
        place_link(&folder.join(entry), &mirrored.join(entry))?;
    }
    for existing in std::fs::read_dir(folder)?.flatten() {
        let gone = !entries.contains(&existing.file_name());
        if gone && std::fs::read_link(existing.path()).is_ok_and(|target| target.starts_with(&mirrored)) {
            std::fs::remove_file(existing.path())?;
        }
    }
    Ok(())
}

/// Make `link` a link to `target`, unless the sandbox has its own there.
fn place_link(link: &Path, target: &Path) -> Result<()> {
    match std::fs::read_link(link) {
        Ok(current) if current == target => return Ok(()),
        Ok(current) if is_ours(&current) => std::fs::remove_file(link)?,
        // A link of the sandbox's own.
        Ok(_) => return Ok(()),
        // A file or folder of the sandbox's own.
        Err(_) if link.symlink_metadata().is_ok() => return Ok(()),
        Err(_) => {}
    }
    symlink(target, link)?;
    Ok(())
}

/// A link the daemon made: into a shared settings mount.
fn is_ours(target: &Path) -> bool {
    target.starts_with(CONTAINER_READ_ONLY_SETTINGS_DIR) || target.starts_with(CONTAINER_READ_WRITE_SETTINGS_DIR)
}

/// `BIN_DIR`, as the container sees it.
fn bin_dir_in_container() -> String {
    format!("{CONTAINER_MOUNT_DIR}/{BIN_DIR}")
}

/// Sandbox `name`'s network, created if it's gone: it belongs to the sandbox, like its container.
fn ensure_network(name: &str) -> Result<()> {
    let network = network_name(name);
    if network_subnet_and_gateway(&network).is_err() {
        run_container_showing_messages(&["network", "create", "--internal", &network])?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_shared_settings_and_keeps_the_sandboxs_own() -> Result<()> {
        let home = tempfile::tempdir()?;
        let config = tempfile::tempdir()?;
        let (home, config) = (home.path(), config.path());
        std::fs::write(home.join("CLAUDE.md"), "mac")?;
        for skill in ["a", "b"] {
            std::fs::create_dir_all(home.join("skills").join(skill))?;
        }
        // The sandbox's own: a skill of its own, and one clashing with the Mac's `b`.
        std::fs::create_dir_all(config.join("skills/own"))?;
        std::fs::create_dir_all(config.join("skills/b"))?;
        let mount = |name: &str, sharing| Mount {
            host: home.join(name),
            in_config_dir: PathBuf::from(name),
            sharing,
        };
        let mounts = [
            mount("CLAUDE.md", Sharing::ReadOnly),
            mount("skills", Sharing::ReadOnlyPerFile),
            mount("projects/-app", Sharing::ReadWrite),
        ];
        link_host_agent_config(config, &mounts)?;

        let target = |path: &str| std::fs::read_link(config.join(path)).ok();
        assert_eq!(target("CLAUDE.md"), Some(PathBuf::from("/mnt/container-sandbox-settings/CLAUDE.md")));
        assert_eq!(target("skills/a"), Some(PathBuf::from("/mnt/container-sandbox-settings/skills/a")));
        assert_eq!(target("skills/b"), None, "the sandbox's own wins");
        assert!(config.join("skills/own").is_dir(), "the sandbox's own is kept");
        assert_eq!(
            target("projects/-app"),
            Some(PathBuf::from("/mnt/container-sandbox-read-write-settings/projects/-app"))
        );

        // Gone from the Mac: its link goes; the sandbox's own stays.
        std::fs::remove_dir(home.join("skills/a"))?;
        link_host_agent_config(config, &mounts)?;
        assert!(config.join("skills/a").symlink_metadata().is_err());
        assert!(config.join("skills/b").is_dir() && config.join("skills/own").is_dir());
        Ok(())
    }
}
