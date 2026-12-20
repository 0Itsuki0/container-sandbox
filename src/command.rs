use clap::{Parser, Subcommand};
use clap::builder::PossibleValuesParser;
use container_sandbox::agent;
use container_sandbox::sandbox::{PortMapping, Volume};

#[derive(Debug, Parser)]
#[command(
    name = "container-sandbox",
    version,
    about = "Run AI agents in sandboxes on Apple container",
    long_about = "Run AI agents in sandboxes on Apple container.\n\n\
        Each sandbox is a container with the directory it was created from mounted at the same path. \
        The agent's credentials stay on this Mac; the sandbox never holds them.",
    after_help = "Examples:\n  \
        # Run claude in a new sandbox for this directory\n  \
        container-sandbox run claude\n\n  \
        # Create sandbox \"api\" for this directory, or continue it\n  \
        container-sandbox run claude --name api\n\n  \
        # Let it work on a task in the background\n  \
        container-sandbox run claude --name api --detach \"fix the failing tests\"\n\n  \
        # List sandboxes, then remove one\n  \
        container-sandbox ls\n  \
        container-sandbox rm api"
)]
pub(crate) enum Command {
    /// Run an agent in a sandbox
    #[command(
        long_about = "Run an agent in a sandbox for the current directory, creating it if needed.\n\n\
            Without --name, every run creates a new sandbox. To continue one, pass its name or UUID (see ls).\n\n\
            The current directory becomes the sandbox's workspace, mounted at the same path. \
            The workspace and --ro are fixed when the sandbox is created; \
            running an existing sandbox from another directory or with another --ro is refused.\n\n\
            Attached (the default), an existing sandbox resumes its last session. \
            If it's still working on a detached task, you're asked before that task is stopped.\n\n\
            With --detach, the agent works on TASK in the background and the sandbox stops when it's done; \
            a sandbox that's already running is refused.\n\n\
            The agent's settings come from this shell's config. \
            If it differs from the one the sandbox uses, you're asked which to use.",
        after_help = "Examples:\n  \
            # A new sandbox for this directory\n  \
            container-sandbox run claude\n\n  \
            # Create sandbox \"api\", or continue it (resumes its last session)\n  \
            container-sandbox run claude --name api\n\n  \
            # Create sandbox \"docs\" with the workspace read-only\n  \
            container-sandbox run claude --name docs --ro\n\n  \
            # Work on a task in the background; run --name api again to attach\n  \
            container-sandbox run claude --name api --detach \"fix the failing tests\""
    )]
    Run {
        /// The agent to run
        #[arg(value_parser = agent_names())]
        agent: String,
        /// Name of the sandbox to create or continue [default: a new UUID]
        #[arg(short, long)]
        name: Option<String>,
        /// Work on TASK in the background instead of attaching
        #[arg(short, long, value_name = "TASK")]
        detach: Option<String>,
        /// With --detach: show a notification when the task ends
        #[arg(long)]
        notify: bool,
        /// Publish a port: [HOST_IP:]HOST_PORT:CONTAINER_PORT (host IP: 0.0.0.0). Replaces the
        /// sandbox's ports; without it, they're kept
        #[arg(short, long, value_name = "PORTS")]
        publish: Vec<PortMapping>,
        /// Mount a host path or a named volume: HOST[:TARGET][:ro] (target: the same path) or
        /// NAME:TARGET[:ro]. Fixed when the sandbox is created. A mounted file stops following edits
        /// saved by renaming
        #[arg(short, long, value_name = "VOLUME")]
        volume: Vec<Volume>,
        /// Mount the workspace read-only (fixed when the sandbox is created)
        #[arg(short, long)]
        ro: bool,
    },
    /// Stop a sandbox without removing it
    #[command(
        long_about = "Stop a sandbox without removing it.\n\n\
            Its state is kept: run it again (run AGENT --name NAME) to continue.",
        after_help = "Example:\n  container-sandbox stop api"
    )]
    Stop {
        /// The sandbox's name, as shown by ls
        name: String,
    },
    /// Remove sandboxes, or all of them, and the images only they used
    #[command(
        long_about = "Remove sandboxes and their stored credentials, then delete the images their \
            containers used that no container uses any more.\n\n\
            Kept: the workspace, and the agent's sessions on this Mac.\n\n\
            While a sandbox to remove is running, nothing is removed: that would lose its work in \
            progress. --force stops and removes it.",
        after_help = "Examples:\n  container-sandbox rm api\n  container-sandbox rm api web\n  container-sandbox rm --all\n  container-sandbox rm api --force"
    )]
    Rm {
        /// The sandboxes' names, as shown by ls
        #[arg(value_name = "NAME", required_unless_present = "all", conflicts_with = "all")]
        names: Vec<String>,
        /// Remove every sandbox
        #[arg(short, long)]
        all: bool,
        /// Remove the sandboxes even if they are running
        #[arg(short, long)]
        force: bool,
    },
    /// Remove all stopped sandboxes, and the images only they used
    #[command(long_about = "Remove all stopped sandboxes, as rm does for each, then delete the images \
        their containers used that no container uses any more.\n\n\
        Running sandboxes are left alone; so are images nothing of ours used. Kept: their workspaces, \
        and the agent's sessions on this Mac.")]
    Prune,
    /// List sandboxes
    Ls,
    /// Set or clear a sandbox's published ports
    #[command(
        long_about = "Set or clear a sandbox's published ports: [HOST_IP:]HOST_PORT:CONTAINER_PORT, the \
            host IP 0.0.0.0 unless given.\n\n\
            Ports are published while the sandbox runs, from its next start.",
        after_help = "Examples:\n  container-sandbox port set api 8080:3000\n  container-sandbox port clear api"
    )]
    Port {
        #[command(subcommand)]
        command: PortCommand,
    },
    /// Manage the daemon
    #[command(long_about = "Manage the sandbox daemon.\n\n\
        The other commands start it automatically when they need it; it exits when idle.")]
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum PortCommand {
    /// Replace a sandbox's published ports
    Set {
        /// The sandbox's name, as shown by ls
        name: String,
        /// [HOST_IP:]HOST_PORT:CONTAINER_PORT
        #[arg(required = true, value_name = "PORTS")]
        ports: Vec<PortMapping>,
    },
    /// Remove a sandbox's published ports
    Clear {
        /// The sandbox's name, as shown by ls
        name: String,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum DaemonCommand {
    /// Start the daemon
    Start,
    /// Stop the daemon and the running sandboxes
    #[command(long_about = "Stop the daemon, and the running sandboxes first: they can't work without it.\n\n\
        Their state is kept; run them again to continue. The next command starts the daemon again.\n\n\
        While a sandbox is running, nothing is stopped: that would lose its work in progress. \
        --force stops it.")]
    Stop {
        /// Stop the daemon even if sandboxes are running
        #[arg(short, long)]
        force: bool,
    },
    /// Show the daemon's status
    Status,
    /// Show the daemon's log
    Logs,
    /// Run the daemon in this process
    #[command(long_about = "Run the daemon in this process: what start launches in the background.")]
    Run,
}

/// The agents `run` accepts, from `agent::ALL`.
fn agent_names() -> PossibleValuesParser {
    PossibleValuesParser::new(agent::ALL.iter().map(|(name, _)| *name))
}
