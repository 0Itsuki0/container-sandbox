use anyhow::Result;
use command::{Access, Command, DaemonCommand, replacement};
use container_sandbox::daemon;
use container_sandbox::sandbox::sandbox_process;

mod command;

// Maybe forwarding all additional arguments directly to container, such as app storage and etc.
fn main() -> Result<()> {
    // let _cli = Cli::parse();
    match Command::parse_grouped() {
        Command::Daemon { command } => match command {
            DaemonCommand::Start => daemon::start_daemon()?,
            DaemonCommand::Stop { force } => daemon::stop_daemon(force)?,
            DaemonCommand::Status => daemon::print_daemon_status()?,
            DaemonCommand::Logs => daemon::print_daemon_log()?,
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

    Ok(())
}
