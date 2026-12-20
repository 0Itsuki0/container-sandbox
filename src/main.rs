
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use command::{Command, DaemonCommand};
use container_sandbox::agent;
use container_sandbox::daemon::{self, DaemonResponse, DaemonRequest};

mod command;

// Maybe forwarding all additional arguments directly to container, such as app storage and etc.
fn main() -> Result<()> {
    // let _cli = Cli::parse();
    match Command::parse() {
        Command::Daemon { command } => match command {
            DaemonCommand::Start => daemon::start_daemon()?,
            DaemonCommand::Stop { force } => daemon::stop_daemon(force)?,
            DaemonCommand::Status => print_daemon_status()?,
            DaemonCommand::Logs => print!("{}", std::fs::read_to_string(daemon::log_path()?).unwrap_or_default()),
            DaemonCommand::Run => daemon::run()?,
        },
        Command::Run { agent, name, detach, ro } => run(agent, name, detach, ro)?,
        Command::Stop { id } => send_request(DaemonRequest::Stop { id })?,
        Command::Rm { id } => send_request(DaemonRequest::Rm { id })?,
        Command::Prune => send_request(DaemonRequest::Prune)?,
        Command::Ls => ls()?,
    }
    // ensure!(
    //     cli.from.agent != cli.to.agent,
    //     "source and destination agents must be different"
    // );
    // let from = providers::get(&cli.from.agent)
    //     .with_context(|| format!("unsupported source agent: {}", cli.from.agent))?;
    // let to = providers::get(&cli.to.agent)
    //     .with_context(|| format!("unsupported destination agent: {}", cli.to.agent))?;
    // let workspace = match cli.workspace {
    //     Some(path) => path,
    //     None => std::env::current_dir()?,
    // };
    // let source_session = cli
    //     .from
    //     .session
    //     .as_deref()
    //     .context("source session is required")?;
    // let history = from.history(source_session, &workspace)?;
    // let destination_session = to.write_history(&history, cli.to.session.as_deref(), &workspace)?;
    // println!(
    //     "Synced {} events to {}:{}",
    //     history.len(),
    //     to.agent(),
    //     destination_session
    // );
    Ok(())
}

/// Like running the agent on the host: the shell's `ANTHROPIC_API_KEY` is offered, Claude asks to use it.
/// The current directory is the sandbox's workspace, mounted at the same path.
fn run(agent: String, name: Option<String>, detach: Option<String>, read_only: bool) -> Result<()> {
    let api_key = std::env::var("ANTHROPIC_API_KEY").ok();
    let workspace = std::env::current_dir()?.canonicalize()?;
    let provider = agent::get(&agent, None).with_context(|| format!("unsupported agent: {agent}"))?;
    // From this shell's environment, like `api_key`; compared with the sandbox's own.
    let mut config_home = provider.config_home()?;
    if let Some(id) = &name
        && let Some(old) = registered_config_home(id)?
    {
        config_home = choose_config_home(id, &old, config_home)?;
    }
    let mut request = DaemonRequest::PrepareRun {
        name,
        agent,
        api_key,
        detach: detach.clone(),
        workspace,
        read_only,
        config_home,
    };
    let (session, response) = daemon::open_session(daemon::connect_to_daemon()?, &request)?;
    let DaemonResponse::RunPrepared { id, running } = response else {
        bail!("unexpected response from the daemon");
    };

    if detach.is_some() {
        let started = run_container(&["start", &id]);
        daemon::close_session(session);
        started?;
        println!("{id}: running detached");
        return Ok(());
    }
    // `container` can't attach to a running container: stop it, then resume attached.
    let mut session = session;
    if running {
        print!("{id} is running. Stop it and resume here? [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !answer.trim().eq_ignore_ascii_case("y") {
            daemon::close_session(session);
            return Ok(());
        }
        run_container(&["stop", &id])?;
        // Prepared again now that it's stopped: the sandbox is attached from here on.
        daemon::close_session(session);
        if let DaemonRequest::PrepareRun { name, .. } = &mut request {
            *name = Some(id.clone());
        }
        session = daemon::open_session(daemon::connect_to_daemon()?, &request)?.0;
    }
    let status = Process::new("container")
        .args(["start", "-a", "-i", &id])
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

fn send_request(request: DaemonRequest) -> Result<()> {
    let (session, _) = daemon::open_session(daemon::connect_to_daemon()?, &request)?;
    daemon::close_session(session);
    Ok(())
}

fn ls() -> Result<()> {
    let (session, response) = daemon::open_session(daemon::connect_to_daemon()?, &DaemonRequest::List)?;
    daemon::close_session(session);
    let DaemonResponse::Sandboxes(sandboxes) = response else {
        bail!("unexpected response from the daemon");
    };
    println!("{:<38} {:<8} {:<9} {:<17} WORKSPACE", "SANDBOX", "AGENT", "STATUS", "CREATED");
    for sandbox in sandboxes {
        let mode = if sandbox.read_only { " (ro)" } else { "" };
        println!(
            "{:<38} {:<8} {:<9} {:<17} {}{mode}",
            sandbox.id,
            sandbox.agent,
            sandbox.state.to_string(),
            sandbox.created.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string(),
            sandbox.workspace.display()
        );
    }
    Ok(())
}

/// Run `container args…`, failing on a non-zero exit.
fn run_container(args: &[&str]) -> Result<()> {
    let output = Process::new("container").args(args).stdin(Stdio::null()).output()?;
    ensure!(
        output.status.success(),
        "`container {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

fn print_daemon_status() -> Result<()> {
    let status = daemon::daemon_status()?;
    let state = match status.pid {
        Some(pid) => format!("● running (pid {pid})"),
        None => "○ stopped".to_owned(),
    };
    println!("Status:  {state}");
    println!("Socket:  {}", status.socket.display());
    println!("Logs:    {}", status.log.display());
    Ok(())
}

/// Sandbox `id`'s config home in the registry; `None` for a new sandbox, or one made before it was kept.
fn registered_config_home(id: &str) -> Result<Option<PathBuf>> {
    let (session, response) = daemon::open_session(daemon::connect_to_daemon()?, &DaemonRequest::List)?;
    daemon::close_session(session);
    let DaemonResponse::Sandboxes(sandboxes) = response else {
        bail!("unexpected response from the daemon");
    };
    Ok(sandboxes
        .into_iter()
        .find(|sandbox| sandbox.id == id && !sandbox.config_home.as_os_str().is_empty())
        .map(|sandbox| sandbox.config_home))
}

/// The config home for this run of sandbox `id`: its own (`old`) vs this shell's (`new`).
fn choose_config_home(id: &str, old: &Path, new: PathBuf) -> Result<PathBuf> {
    let (old_display, new_display) = (old.display(), new.display());
    match (old == new, old.exists(), new.exists()) {
        (true, true, _) => Ok(new),
        (true, false, _) => bail!("{id}'s config home {old_display} no longer exists"),
        (false, false, true) => {
            eprintln!(
                "warning: {id}'s config home {old_display} no longer exists; using {new_display}: its earlier sessions can't be resumed"
            );
            Ok(new)
        }
        (false, true, false) => {
            eprintln!("warning: {new_display} doesn't exist; {id} keeps {old_display}");
            Ok(old.to_path_buf())
        }
        (false, false, false) => bail!("neither {old_display} nor {new_display} exists"),
        (false, true, true) => {
            ensure!(
                std::io::stdin().is_terminal(),
                "{id} uses {old_display}, this shell {new_display}: run it in a terminal to choose"
            );
            eprint!(
                "{id} uses {old_display}; this shell uses {new_display}.\nSwitch to {new_display}? The sandbox won't see its sessions under {old_display}. [y/N] "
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
