use anyhow::Result;
use clap::Parser;
use command::{Access, Command, DaemonCommand, replacement};
use container_sandbox::daemon;
use container_sandbox::sandbox::sandbox_process;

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
        Command::Run { agent, name, detach, notify, publish, volume, network, rm, ro } => {
            sandbox_process::run(agent, name, detach, notify, publish, volume, network, rm, ro)?
        }
        Command::Stop { name } => sandbox_process::stop(&name)?,
        Command::Rm { names, all, force } => {
            let names = if all { sandbox_process::all_sandbox_names()? } else { names };
            sandbox_process::rm(&names, force)?
        }
        Command::Prune => sandbox_process::prune()?,
        Command::Ls => sandbox_process::ls()?,
        Command::Inspect { name } => sandbox_process::inspect(&name)?,
        Command::Update { name, access, volume, publish, network, force } => {
            let read_only = access.map(|access| access == Access::Ro);
            let volumes = replacement(volume, "-v")?;
            let ports = replacement(publish, "-p")?;
            sandbox_process::update(&name, read_only, volumes, ports, network, force)?
        }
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
