//! Processing sandboxes: `run`, `inspect`, `update`, `ls`, `stop`, `rm`, `prune`, as the CLI runs
//! them. `run` creates the sandbox (or its container) itself, so an image download shows here, has the
//! daemon prepare it (the proxy's CA and route, this run's credential and scripts), then starts the
//! container itself; the others need no daemon and don't start it. If it runs, `stop`, `rm` and `prune` first tell it to
//! forget the sandbox (its proxy route, its running entry, so a stop asked for doesn't notify).

use std::collections::BTreeSet;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};

use super::container::{
    ContainerState, container_image, container_states, image_exists, images_in_use, network_name,
    run_container, run_container_showing_messages, start_attached,
};
use super::lock;
use super::Sandbox;
use super::registry;
use super::{PortMapping, Volume};
use super::setup::{self, SettingsUpdate, Workspace};
use crate::daemon::{self, DaemonRequest, DaemonResponse, HostListeners};
use super::NetworkPolicy;
use crate::credential::keychain;
use crate::{agent, paths};

/// Like running the agent on the host: the shell's `ANTHROPIC_API_KEY` is offered, Claude asks to use it.
/// The current directory is the sandbox's workspace, mounted at the same path.
pub fn run(
    agent: String,
    name: Option<String>,
    detach_task: Option<String>,
    notify_on_exit: bool,
    publish: Vec<PortMapping>,
    volumes: Vec<Volume>,
    network: Option<NetworkPolicy>,
    remove_after_run: bool,
    read_only: bool,
) -> Result<()> {
    if notify_on_exit && detach_task.is_none() {
        eprintln!("warning: --notify only applies with --detach; ignored");
    }
    let api_key = std::env::var("ANTHROPIC_API_KEY").ok();
    let workspace = std::env::current_dir()?.canonicalize()?;
    let provider = agent::get(&agent, None).with_context(|| format!("unsupported agent: {agent}"))?;
    // From this shell's environment, like `api_key`; compared with the sandbox's own.
    let mut config_home = provider.config_home()?;
    let volumes: Vec<Volume> = volumes.into_iter().map(Volume::resolved).collect::<Result<_>>()?;
    if let Some(requested_name) = &name
        && let Some(existing) = registry::find(requested_name)?
    {
        warn_creation_settings_ignored(&existing, read_only, &publish, &volumes, network.as_ref());
        config_home = choose_config_home(requested_name, &existing.config_home, config_home)?;
    }
    let name = name.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let workspace = Workspace { path: workspace, read_only, config_home: config_home.clone() };
    let network = network.unwrap_or_default();
    setup::ensure_created(&name, &agent, &publish, &volumes, &network, &workspace, &HostListeners)?;
    let request = DaemonRequest::PrepareRun {
        name: name.clone(),
        agent,
        api_key,
        detach_task: detach_task.clone(),
        notify_on_exit: notify_on_exit && detach_task.is_some(),
        remove_after_run,
        config_home,
    };
    let (session, response) = daemon::open_session(daemon::connect_to_daemon()?, &request)?;
    let DaemonResponse::RunPrepared { mut container_id, running } = response else {
        bail!("unexpected response from the daemon");
    };
    if let Some(sandbox) = registry::find(&name)? {
        print_configuration(&sandbox);
    }

    if detach_task.is_some() {
        let started = run_container_showing_messages(&["start", &container_id]);
        daemon::close_session(session);
        started?;
        println!("{name}: running detached");
        return Ok(());
    }
    // `container` can't attach to a running container: stop it, then resume attached.
    let mut session = session;
    if running {
        print!("{name} is running. Stop it and resume here? [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !answer.trim().eq_ignore_ascii_case("y") {
            daemon::close_session(session);
            return Ok(());
        }
        // The daemon forgets it first: a stop asked for doesn't notify.
        stop(&name)?;
        // Prepared again now that it's stopped: the sandbox is attached from here on.
        daemon::close_session(session);
        let response;
        (session, response) = daemon::open_session(daemon::connect_to_daemon()?, &request)?;
        let DaemonResponse::RunPrepared { container_id: prepared_container_id, .. } = response else {
            bail!("unexpected response from the daemon");
        };
        container_id = prepared_container_id;
    }
    let status = start_attached(&container_id);
    // Before `process::exit`, which skips destructors.
    daemon::close_session(session);
    let status = status?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// Change sandbox `name`'s settings; each `None` keeps its own. A running sandbox is refused,
/// unless `force`, which stops it first. Volumes and the workspace's access rebuild its container.
pub fn update(
    name: &str,
    read_only: Option<bool>,
    volumes: Option<Vec<Volume>>,
    ports: Option<Vec<PortMapping>>,
    network: Option<NetworkPolicy>,
    force: bool,
) -> Result<()> {
    let volumes = volumes.map(|volumes| volumes.into_iter().map(Volume::resolved).collect::<Result<Vec<_>>>()).transpose()?;
    if force {
        stop(name)?;
    }
    let container_rebuilt =
        setup::update(name, SettingsUpdate { read_only, volumes, ports, network }, &HostListeners)?;
    if container_rebuilt {
        eprintln!(
            "note: {name}'s container was rebuilt: what was installed in it, and the agent's state in its home folder (~/.claude.json), are gone"
        );
    }
    let sandbox = registry::find(name)?.ok_or_else(|| anyhow!("no sandbox {name}"))?;
    print_configuration(&sandbox);
    Ok(())
}

/// Sandbox `name`'s configuration, as `run` prints it before starting it; without the daemon.
pub fn inspect(name: &str) -> Result<()> {
    let sandbox = registry::find(name)?.ok_or_else(|| anyhow!("no sandbox {name}"))?;
    print_configuration(&sandbox);
    Ok(())
}

/// `--ro`, `-p`, `-v` and `--network` count only when `run` creates a sandbox: for `existing`, say
/// which given ones differ from its own, which are used.
fn warn_creation_settings_ignored(
    existing: &Sandbox,
    read_only: bool,
    ports: &[PortMapping],
    volumes: &[Volume],
    network: Option<&NetworkPolicy>,
) {
    let name = &existing.name;
    if read_only && !existing.read_only {
        eprintln!("warning: {name} was created read-write; ignoring --ro (update it to change)");
    }
    if !ports.is_empty() && ports != existing.ports {
        eprintln!("warning: {name} was created with ports [{}]; ignoring -p (update it to change)", ports_text(&existing.ports));
    }
    if !volumes.is_empty() && volumes != existing.volumes {
        eprintln!("warning: {name} was created with volumes [{}]; ignoring -v (update it to change)", volumes_text(&existing.volumes));
    }
    if let Some(network) = network
        && *network != existing.network
    {
        eprintln!("warning: {name} was created with network {}; ignoring --network (update it to change)", existing.network);
    }
}

/// The sandbox's configuration, before its container starts.
fn print_configuration(sandbox: &Sandbox) {
    let access = if sandbox.read_only { "read-only" } else { "read/write" };
    println!("sandbox {}", sandbox.name);
    println!("  workspace {}", sandbox.workspace.display());
    println!("  access    {}", access);
    println!("  ports     {}", or_none(ports_text(&sandbox.ports)));
    println!("  volumes   {}", or_none(volumes_text(&sandbox.volumes)));
    println!("  network   {}", sandbox.network);
    if sandbox.remove_after_run {
        println!("  removed   when its agent exits (--rm)");
    }
}

fn ports_text(ports: &[PortMapping]) -> String {
    ports.iter().map(PortMapping::to_string).collect::<Vec<_>>().join(", ")
}

fn volumes_text(volumes: &[Volume]) -> String {
    volumes.iter().map(Volume::to_string).collect::<Vec<_>>().join(", ")
}

fn or_none(text: String) -> String {
    if text.is_empty() { "none".to_owned() } else { text }
}

/// Every sandbox, running or stopped, read from the registry and `container`: no daemon.
pub fn ls() -> Result<()> {
    println!(
        "{:<38} {:<8} {:<9} {:<38} {:<17} {:<6} {:<24} {:<32} {:<32} WORKSPACE",
        "NAME", "AGENT", "STATUS", "SESSION", "CREATED", "ACCESS", "PORTS", "VOLUMES", "NETWORK"
    );
    let states = container_states()?;
    for sandbox in registry::list()? {
        // No container: stopped; the next `run` creates it.
        let state = states.get(&sandbox.container_id).copied().unwrap_or(ContainerState::Stopped);
        println!(
            "{:<38} {:<8} {:<9} {:<38} {:<17} {:<6} {:<24} {:<32} {:<32} {}",
            sandbox.name,
            sandbox.agent,
            state.to_string(),
            sandbox.session_id,
            sandbox.created.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string(),
            if sandbox.read_only { "ro" } else { "rw" },
            ports_text(&sandbox.ports),
            volumes_text(&sandbox.volumes),
            sandbox.network.to_string(),
            sandbox.workspace.display()
        );
    }
    Ok(())
}

/// Stop sandbox `name`'s container, if it runs. Its state is kept; the next `run` resumes it.
pub fn stop(name: &str) -> Result<()> {
    daemon::forget_sandbox(name)?;
    if stop_container_of(name)? {
        println!("sandbox {name} stopped");
    } else {
        println!("sandbox {name} isn't running");
    }
    Ok(())
}

/// Stop sandbox `name`'s container under its lock, telling no daemon: the daemon's `daemon stop`
/// uses it on itself. Whether it was running.
pub(crate) fn stop_container_of(name: &str) -> Result<bool> {
    let _sandbox_lock = lock::acquire(name)?;
    let sandbox = registry::find(name)?.ok_or_else(|| anyhow!("no sandbox {name}"))?;
    stop_if_running(&sandbox)
}

/// The sandboxes whose container runs.
pub(crate) fn running_sandboxes() -> Result<Vec<Sandbox>> {
    let states = container_states()?;
    Ok(registry::list()?
        .into_iter()
        .filter(|sandbox| states.get(&sandbox.container_id) == Some(&ContainerState::Running))
        .collect())
}

/// Remove sandboxes `names`: their containers, networks, credentials, files, registry entries. Not
/// their images, like `container rm`: the next `run` doesn't download them again.
/// All or nothing: refused, removing nothing, if one doesn't exist, or one is running unless
/// `force` (that would lose its work in progress).
pub fn rm(names: &[String], force: bool) -> Result<()> {
    let mut names = names.to_vec();
    // Taken in one order by everyone: two `rm`s of overlapping sandboxes don't deadlock.
    names.sort();
    names.dedup();
    // All held first: none starts between the check and its removal.
    let sandbox_locks = names.iter().map(|name| lock::acquire(name)).collect::<Result<Vec<_>>>()?;
    let mut sandboxes = Vec::new();
    let mut missing = Vec::new();
    for (name, sandbox_lock) in names.iter().zip(&sandbox_locks) {
        match registry::find(name)? {
            Some(sandbox) => sandboxes.push(sandbox),
            None => {
                // Taking the lock made its lock file: removed again.
                sandbox_lock.delete_file()?;
                missing.push(name.as_str());
            }
        }
    }
    ensure!(missing.is_empty(), "no sandbox {}. Nothing removed", missing.join(", "));
    if !force {
        ensure_none_running(&sandboxes)?;
    }
    for (sandbox, sandbox_lock) in sandboxes.iter().zip(sandbox_locks) {
        remove_sandbox(sandbox)?;
        sandbox_lock.delete_file()?;
        println!("sandbox {} removed", sandbox.name);
    }
    Ok(())
}

/// Every sandbox's name, for `rm --all`.
pub fn all_sandbox_names() -> Result<Vec<String>> {
    Ok(registry::list()?.into_iter().map(|sandbox| sandbox.name).collect())
}

/// Fail if any of `sandboxes` is running, naming them.
fn ensure_none_running(sandboxes: &[Sandbox]) -> Result<()> {
    let states = container_states()?;
    let running: Vec<&str> = sandboxes
        .iter()
        .filter(|sandbox| states.get(&sandbox.container_id) == Some(&ContainerState::Running))
        .map(|sandbox| sandbox.name.as_str())
        .collect();
    ensure!(
        running.is_empty(),
        "running: {}. Nothing removed; --force stops and removes running sandboxes, losing their work in progress",
        running.join(", ")
    );
    Ok(())
}

/// `rm` every sandbox that isn't running, with or without a container (a sandbox started
/// meanwhile fails it, removing nothing, like `rm`); then delete the agents' images no container
/// uses any more, ours or not. Other images are left alone.
pub fn prune() -> Result<()> {
    let states = container_states()?;
    let stopped: Vec<String> = registry::list()?
        .into_iter()
        .filter(|sandbox| states.get(&sandbox.container_id) != Some(&ContainerState::Running))
        .map(|sandbox| sandbox.name)
        .collect();
    rm(&stopped, false)?;
    // Checked first: `container image rm` deletes an image a container still uses (tested).
    let in_use = images_in_use()?;
    let agent_images: BTreeSet<&str> = agent::ALL.iter().map(|(_, new)| new(None).image()).collect();
    let mut images_deleted = 0;
    for image in agent_images {
        if !in_use.contains(image) && image_exists(image) {
            run_container_showing_messages(&["image", "rm", image])?;
            images_deleted += 1;
            println!("image {image} deleted");
        }
    }
    if stopped.is_empty() && images_deleted == 0 {
        println!("nothing to prune");
    }
    Ok(())
}

/// Under `sandbox`'s lock.
fn remove_sandbox(sandbox: &Sandbox) -> Result<()> {
    daemon::forget_sandbox(&sandbox.name)?;
    stop_if_running(sandbox)?;
    if container_image(&sandbox.container_id)?.is_some() {
        run_container_showing_messages(&["rm", &sandbox.container_id])?;
    }
    // Refused while a container refers to it: the container goes first.
    let _ = run_container(&["network", "delete", &network_name(&sandbox.name)]);
    if let Some(provider) = agent::get(&sandbox.agent, None) {
        keychain::delete_credential(&sandbox.name, provider.as_ref())?;
    }
    let _ = std::fs::remove_dir_all(paths::sandbox_dir(&sandbox.name)?);
    let _ = std::fs::remove_dir_all(paths::read_only_mirror_dir(&sandbox.name)?);
    let _ = std::fs::remove_dir_all(paths::mount_sources_dir(&sandbox.name)?);
    let _ = std::fs::remove_dir_all(paths::sandbox_settings_dir(&sandbox.name)?);
    registry::remove(&sandbox.name)
}

/// Whether it was running.
fn stop_if_running(sandbox: &Sandbox) -> Result<bool> {
    let running = container_states()?.get(&sandbox.container_id) == Some(&ContainerState::Running);
    if running {
        run_container_showing_messages(&["stop", &sandbox.container_id])?;
    }
    Ok(running)
}

/// The config home for this run of sandbox `name`: its recorded one (`registered_home`) vs this shell's (`shell_home`).
fn choose_config_home(name: &str, registered_home: &Path, shell_home: PathBuf) -> Result<PathBuf> {
    let (registered_display, shell_display) = (registered_home.display(), shell_home.display());
    match (registered_home == shell_home, registered_home.exists(), shell_home.exists()) {
        (true, true, _) => Ok(shell_home),
        (true, false, _) => bail!("{name}'s config home {registered_display} no longer exists"),
        (false, false, true) => {
            eprintln!(
                "warning: {name}'s config home {registered_display} no longer exists; using {shell_display}: its earlier sessions can't be resumed"
            );
            Ok(shell_home)
        }
        (false, true, false) => {
            eprintln!("warning: {shell_display} doesn't exist; {name} keeps {registered_display}");
            Ok(registered_home.to_path_buf())
        }
        (false, false, false) => bail!("neither {registered_display} nor {shell_display} exists"),
        (false, true, true) => {
            ensure!(
                std::io::stdin().is_terminal(),
                "{name} uses {registered_display}, this shell {shell_display}: run it in a terminal to choose"
            );
            eprint!(
                "{name} uses {registered_display}; this shell uses {shell_display}.\nSwitch to {shell_display}? The sandbox won't see its sessions under {registered_display}. [y/N] "
            );
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            Ok(if answer.trim().eq_ignore_ascii_case("y") { shell_home } else { registered_home.to_path_buf() })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_home_choice_without_a_prompt() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (a, b, gone) = (dir.path().join("a"), dir.path().join("b"), dir.path().join("gone"));
        std::fs::create_dir_all(&a)?;
        std::fs::create_dir_all(&b)?;
        assert_eq!(choose_config_home("s", &a, a.clone())?, a, "same, exists");
        assert!(choose_config_home("s", &gone, gone.clone()).is_err(), "same, missing");
        assert_eq!(choose_config_home("s", &gone, b.clone())?, b, "old missing: new");
        assert_eq!(choose_config_home("s", &a, gone.clone())?, a, "new missing: old");
        assert!(choose_config_home("s", &gone, dir.path().join("gone2")).is_err(), "both missing");
        Ok(())
    }
}
