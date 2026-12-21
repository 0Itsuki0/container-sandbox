use std::str::FromStr;

use anyhow::ensure;
use clap::{Parser, Subcommand, ValueEnum};
use clap::builder::PossibleValuesParser;
use container_sandbox::agent;
use container_sandbox::egress::NetworkPolicy;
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
            The workspace is fixed when the sandbox is created: running an existing sandbox from another \
            directory is refused. --ro, -p, -v and --network count only then: given again with other values, \
            they're ignored with a warning (update changes them).\n\n\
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
        #[arg(long)]
        name: Option<String>,
        /// Work on TASK in the background instead of attaching
        #[arg(short, long, value_name = "TASK")]
        detach: Option<String>,
        /// With --detach: show a notification when the task ends
        #[arg(long)]
        notify: bool,
        /// Publish a port: [HOST_IP:]HOST_PORT:CONTAINER_PORT (host IP: 0.0.0.0). When the sandbox is
        /// created [default: none, no port is published]
        #[arg(short, long, value_name = "PORTS")]
        publish: Vec<PortMapping>,
        /// Mount a host path or a named volume: HOST[:TARGET][:ro] (target: the same path) or
        /// NAME:TARGET[:ro]. When the sandbox is created. A mounted file stops following edits saved
        /// by renaming [default: none, nothing outside the workspace is mounted]
        #[arg(short, long, value_name = "VOLUME")]
        volume: Vec<Volume>,
        /// The hosts it may reach: ACTION:all or ACTION:HOSTS:else-ACTION, ACTION being allow, deny or
        /// ask (a dialog on this Mac per connection); a host matches exactly, *.HOST its subdomains.
        /// The agent's own hosts are always allowed. When the sandbox is created [default: allow:all,
        /// every host]
        #[arg(short, long, value_name = "POLICY")]
        network: Option<NetworkPolicy>,
        /// Remove the sandbox when its agent exits (not when it's stopped)
        #[arg(long)]
        rm: bool,
        /// Mount the workspace read-only. When the sandbox is created [default: read-write]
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
    /// Remove sandboxes, or all of them
    #[command(
        long_about = "Remove sandboxes and their stored credentials. Their images stay, so the next \
            run doesn't download them again; prune deletes them.\n\n\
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
    /// Remove all stopped sandboxes, and the agents' images no container uses
    #[command(long_about = "Remove all stopped sandboxes, as rm does for each, then delete the agents' \
        images that no container uses any more.\n\n\
        Running sandboxes are left alone; so are images that aren't an agent's. Kept: their \
        workspaces, and the agent's sessions on this Mac.")]
    Prune,
    /// List sandboxes
    Ls,
    /// Show a sandbox's configuration
    #[command(after_help = "Example:\n  container-sandbox inspect api")]
    Inspect {
        /// The sandbox's name, as shown by ls
        name: String,
    },
    /// Change a sandbox's workspace access, volumes, ports or network policy
    #[command(
        long_about = "Change a sandbox's workspace access, volumes, ports or network policy. Each replaces \
            the sandbox's own as a whole; what isn't given is kept.\n\n\
            The workspace's access and the volumes are built into its container: changing them rebuilds \
            it, losing what was installed in it. Ports and the network policy apply from its next start.\n\n\
            A running sandbox isn't changed: stop it first, or use --force.",
        after_help = "Examples:\n  container-sandbox update api -p 8080:3000\n  container-sandbox update api -a ro -v ~/data\n  container-sandbox update api -p none\n  container-sandbox update api -n allow:github.com:else-deny"
    )]
    #[command(group = clap::ArgGroup::new("change").required(true).multiple(true))]
    Update {
        /// The sandbox's name, as shown by ls
        name: String,
        /// How the workspace is mounted [default: unchanged]
        #[arg(short, long, group = "change")]
        access: Option<Access>,
        /// The volumes, replacing its own: HOST[:TARGET][:ro] or NAME:TARGET[:ro]; none for no volumes
        /// [default: unchanged]
        #[arg(short, long, value_name = "VOLUME", group = "change")]
        volume: Vec<ValueOrNone<Volume>>,
        /// The ports, replacing its own: [HOST_IP:]HOST_PORT:CONTAINER_PORT; none for no ports
        /// [default: unchanged]
        #[arg(short, long, value_name = "PORTS", group = "change")]
        publish: Vec<ValueOrNone<PortMapping>>,
        /// The network policy, replacing its own: ACTION:all or ACTION:HOSTS:else-ACTION [default:
        /// unchanged]
        #[arg(short, long, value_name = "POLICY", group = "change")]
        network: Option<NetworkPolicy>,
        /// Update the sandbox even if it is running
        #[arg(short, long)]
        force: bool,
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

/// How `update` mounts the workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Access {
    /// Read-only
    Ro,
    /// Read-write
    Rw,
}

/// One `update -v` or `-p` value, or `none`: no volumes or ports.
#[derive(Clone, Debug)]
pub(crate) enum ValueOrNone<T> {
    Value(T),
    None,
}

impl<T: FromStr<Err = anyhow::Error>> FromStr for ValueOrNone<T> {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        if text == "none" { Ok(Self::None) } else { text.parse().map(Self::Value) }
    }
}

/// `values` as a replacement: `None` keeps the sandbox's own (none given), `none` alone empties them.
pub(crate) fn replacement<T>(values: Vec<ValueOrNone<T>>, option: &str) -> anyhow::Result<Option<Vec<T>>> {
    if values.is_empty() {
        return Ok(None);
    }
    let count = values.len();
    let given: Vec<T> = values
        .into_iter()
        .filter_map(|value| match value {
            ValueOrNone::Value(value) => Some(value),
            ValueOrNone::None => None,
        })
        .collect();
    ensure!(given.is_empty() || given.len() == count, "{option} none can't be given with other {option} values");
    Ok(Some(given))
}

/// The agents `run` accepts, from `agent::ALL`.
fn agent_names() -> PossibleValuesParser {
    PossibleValuesParser::new(agent::ALL.iter().map(|(name, _)| *name))
}
