mod cli;

use std::io::Write;
use std::process::{Command as Process, Stdio};

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use cli::Cli;
use command::Command;
use container_sandbox::agent;
use container_sandbox::daemon::{self, Reply, Request};

mod command;

// Maybe forwarding all additional arguments directly to container, such as app storage and etc.
fn main() -> Result<()> {
    // let _cli = Cli::parse();
    match command::Arguments::parse().command {
        Command::Daemon => daemon::run()?,
        Command::Run { agent, name, detach, ro } => run(agent, name, detach, ro)?,
        Command::Stop { id } => send_request(Request::Stop { id })?,
        Command::Rm { id } => send_request(Request::Rm { id })?,
        Command::Prune => send_request(Request::Prune)?,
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
    // From this shell's environment, like `api_key`.
    let setting_mounts = provider.setting_mounts(&workspace)?;
    let request = Request::Run {
        name,
        agent,
        api_key,
        detach: detach.clone(),
        workspace,
        read_only,
        setting_mounts,
    };
    let (session, reply) = daemon::open_session(daemon::connect_or_start_daemon()?, &request)?;
    let Reply::Run { id, running } = reply else {
        bail!("unexpected reply from the daemon");
    };

    if detach.is_some() {
        let started = run_container(&["start", &id]);
        daemon::close_session(session);
        started?;
        println!("{id}: running detached");
        return Ok(());
    }
    // `container` can't attach to a running container: stop it, then resume attached.
    if running {
        print!("{id} is running a detached task. Stop it and resume attached? [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !answer.trim().eq_ignore_ascii_case("y") {
            daemon::close_session(session);
            return Ok(());
        }
        run_container(&["stop", &id])?;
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

fn send_request(request: Request) -> Result<()> {
    let (session, _) = daemon::open_session(daemon::connect_or_start_daemon()?, &request)?;
    daemon::close_session(session);
    Ok(())
}

fn ls() -> Result<()> {
    let (session, reply) = daemon::open_session(daemon::connect_or_start_daemon()?, &Request::Ls)?;
    daemon::close_session(session);
    let Reply::Ls(sandboxes) = reply else {
        bail!("unexpected reply from the daemon");
    };
    println!("{:<38} {:<8} {:<9} {:<34} WORKSPACE", "SANDBOX", "AGENT", "STATUS", "CREATED");
    for sandbox in sandboxes {
        let mode = if sandbox.read_only { " (ro)" } else { "" };
        println!(
            "{:<38} {:<8} {:<9} {:<34} {}{mode}",
            sandbox.id, sandbox.agent, sandbox.state, sandbox.created, sandbox.workspace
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
