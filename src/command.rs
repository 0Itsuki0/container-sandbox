use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "container-sandbox", version, about = "Sandboxes for AI agents on Apple container.")]
pub(crate) struct Arguments {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Create the sandbox if missing, then run its agent attached (or detached with `--detach`).
    Run {
        /// The agent, e.g. `claude`.
        agent: String,
        /// The sandbox's name; a new uuid if omitted.
        #[arg(long)]
        name: Option<String>,
        /// Run this task headless in the background instead of attaching.
        #[arg(long, value_name = "TASK")]
        detach: Option<String>,
        /// Mount the current directory read-only.
        #[arg(long)]
        ro: bool,
    },
    /// Stop a sandbox, keeping it.
    Stop { id: String },
    /// Remove a sandbox: container, network, credentials.
    Rm { id: String },
    /// Remove every stopped sandbox.
    Prune,
    /// List sandboxes.
    Ls,
    /// Run the daemon (started by the other commands).
    #[command(hide = true)]
    Daemon,
}
