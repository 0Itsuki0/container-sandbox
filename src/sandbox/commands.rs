//! The sandbox commands: `run`, `ls`, `stop`, `rm`, `prune`. `run` has the daemon prepare the
//! sandbox (it owns the proxy and the sandboxes' routes), then starts the container itself; the
//! others need no daemon and don't start it. If it runs, `stop`, `rm` and `prune` first tell it to
//! forget the sandbox (its proxy route, its running entry, so a stop asked for doesn't notify).

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use anyhow::{Context, Result, anyhow, bail, ensure};

use super::container::{ContainerState, container_image, container_states, network_name, run_container};
use super::lock;
use super::registry::{self, Sandbox};
use crate::daemon::{self, DaemonRequest, DaemonResponse};
use crate::egress::Egress;
use crate::{agent, paths};

/// Like running the agent on the host: the shell's `ANTHROPIC_API_KEY` is offered, Claude asks to use it.
/// The current directory is the sandbox's workspace, mounted at the same path.
pub fn run(agent: String, name: Option<String>, detach: Option<String>, notify: bool, read_only: bool) -> Result<()> {
    if notify && detach.is_none() {
        eprintln!("warning: --notify only applies with --detach; ignored");
    }
    let api_key = std::env::var("ANTHROPIC_API_KEY").ok();
    let workspace = std::env::current_dir()?.canonicalize()?;
    let provider = agent::get(&agent, None).with_context(|| format!("unsupported agent: {agent}"))?;
    // From this shell's environment, like `api_key`; compared with the sandbox's own.
    let mut config_home = provider.config_home()?;
    if let Some(requested) = &name
        && let Some(old) = registered_config_home(requested)?
    {
        config_home = choose_config_home(requested, &old, config_home)?;
    }
    let mut request = DaemonRequest::PrepareRun {
        name,
        agent,
        api_key,
        detach: detach.clone(),
        notify_on_exit: notify && detach.is_some(),
        workspace,
        read_only,
        config_home,
    };
    let (session, response) = daemon::open_session(daemon::connect_to_daemon()?, &request)?;
    let DaemonResponse::RunPrepared { name, mut container_id, running } = response else {
        bail!("unexpected response from the daemon");
    };

    if detach.is_some() {
        let started = run_container(&["start", &container_id]).map(|_| ());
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
        if let DaemonRequest::PrepareRun { name: requested, .. } = &mut request {
            *requested = Some(name.clone());
        }
        let response;
        (session, response) = daemon::open_session(daemon::connect_to_daemon()?, &request)?;
        let DaemonResponse::RunPrepared { container_id: prepared, .. } = response else {
            bail!("unexpected response from the daemon");
        };
        container_id = prepared;
    }
    let status = Process::new("container")
        .args(["start", "-a", "-i", &container_id])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("failed to run `container`");
    // Before `process::exit`, which skips destructors.
    daemon::close_session(session);
    let status = status?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// Every sandbox, running or stopped, read from the registry and `container`: no daemon.
pub fn ls() -> Result<()> {
    println!(
        "{:<38} {:<8} {:<9} {:<38} {:<17} {:<6} WORKSPACE",
        "NAME", "AGENT", "STATUS", "SESSION", "CREATED", "ACCESS"
    );
    let states = container_states()?;
    for sandbox in registry::list()? {
        // No container: stopped; the next `run` creates it.
        let state = states.get(&sandbox.container_id).copied().unwrap_or(ContainerState::Stopped);
        println!(
            "{:<38} {:<8} {:<9} {:<38} {:<17} {:<6} {}",
            sandbox.name,
            sandbox.agent,
            state.to_string(),
            sandbox.session_id,
            sandbox.created.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string(),
            if sandbox.read_only { "ro" } else { "rw" },
            sandbox.workspace.display()
        );
    }
    Ok(())
}

/// Stop sandbox `name`'s container, if it runs. Its state is kept; the next `run` resumes it.
pub fn stop(name: &str) -> Result<()> {
    daemon::forget_sandbox(name)?;
    stop_locked(name)
}

/// Stop sandbox `name`'s container under its lock, telling no daemon: the daemon's `daemon stop`
/// uses it on itself.
pub(crate) fn stop_locked(name: &str) -> Result<()> {
    let _lock = lock::lock(name)?;
    let sandbox = registry::find(name)?.ok_or_else(|| anyhow!("no sandbox {name}"))?;
    stop_container(&sandbox)
}

/// The sandboxes whose container runs.
pub(crate) fn running() -> Result<Vec<Sandbox>> {
    let states = container_states()?;
    Ok(registry::list()?
        .into_iter()
        .filter(|sandbox| states.get(&sandbox.container_id) == Some(&ContainerState::Running))
        .collect())
}

/// Remove sandbox `name`: its container, network, credentials, files, registry entry.
pub fn rm(name: &str) -> Result<()> {
    let lock = lock::lock(name)?;
    let sandbox = registry::find(name)?.ok_or_else(|| anyhow!("no sandbox {name}"))?;
    remove(&sandbox)?;
    lock.delete_file()
}

/// `rm` every sandbox that isn't running, with or without a container.
pub fn prune() -> Result<()> {
    for sandbox in registry::list()? {
        let lock = lock::lock(&sandbox.name)?;
        if container_states()?.get(&sandbox.container_id) != Some(&ContainerState::Running) {
            remove(&sandbox)?;
            lock.delete_file()?;
        }
    }
    Ok(())
}

/// Under `sandbox`'s lock.
fn remove(sandbox: &Sandbox) -> Result<()> {
    daemon::forget_sandbox(&sandbox.name)?;
    stop_container(sandbox)?;
    if container_image(&sandbox.container_id)?.is_some() {
        run_container(&["rm", &sandbox.container_id])?;
    }
    // Refused while a container refers to it: the container goes first.
    let _ = run_container(&["network", "delete", &network_name(&sandbox.name)]);
    if let Some(provider) = agent::get(&sandbox.agent, None) {
        Egress::delete_credential(&sandbox.name, provider.as_ref())?;
    }
    let _ = std::fs::remove_dir_all(paths::sandbox_dir(&sandbox.name)?);
    let _ = std::fs::remove_dir_all(paths::read_only_mirror_dir(&sandbox.name)?);
    let _ = std::fs::remove_dir_all(paths::mount_sources_dir(&sandbox.name)?);
    registry::remove(&sandbox.name)
}

fn stop_container(sandbox: &Sandbox) -> Result<()> {
    if container_states()?.get(&sandbox.container_id) == Some(&ContainerState::Running) {
        run_container(&["stop", &sandbox.container_id])?;
    }
    Ok(())
}

/// Sandbox `name`'s config home in the registry; `None` for a new sandbox, or one made before it was kept.
fn registered_config_home(name: &str) -> Result<Option<PathBuf>> {
    Ok(registry::find(name)?
        .map(|sandbox| sandbox.config_home)
        .filter(|config_home| !config_home.as_os_str().is_empty()))
}

/// The config home for this run of sandbox `name`: its own (`old`) vs this shell's (`new`).
fn choose_config_home(name: &str, old: &Path, new: PathBuf) -> Result<PathBuf> {
    let (old_display, new_display) = (old.display(), new.display());
    match (old == new, old.exists(), new.exists()) {
        (true, true, _) => Ok(new),
        (true, false, _) => bail!("{name}'s config home {old_display} no longer exists"),
        (false, false, true) => {
            eprintln!(
                "warning: {name}'s config home {old_display} no longer exists; using {new_display}: its earlier sessions can't be resumed"
            );
            Ok(new)
        }
        (false, true, false) => {
            eprintln!("warning: {new_display} doesn't exist; {name} keeps {old_display}");
            Ok(old.to_path_buf())
        }
        (false, false, false) => bail!("neither {old_display} nor {new_display} exists"),
        (false, true, true) => {
            ensure!(
                std::io::stdin().is_terminal(),
                "{name} uses {old_display}, this shell {new_display}: run it in a terminal to choose"
            );
            eprint!(
                "{name} uses {old_display}; this shell uses {new_display}.\nSwitch to {new_display}? The sandbox won't see its sessions under {old_display}. [y/N] "
            );
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            Ok(if answer.trim().eq_ignore_ascii_case("y") { new } else { old.to_path_buf() })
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
