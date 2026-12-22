use std::str::FromStr;

use anyhow::ensure;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use clap::builder::PossibleValuesParser;
use container_sandbox::agent;
use container_sandbox::sandbox::NetworkPolicy;
use container_sandbox::sandbox::{PortMapping, Volume};

#[derive(Debug, Parser)]
#[command(
    name = "container-sandbox",
    version,
    about = "Container Sandboxes creates isolated sandbox environments for AI agents, powered by Apple container.",
    long_about = "Container Sandboxes creates isolated sandbox environments for AI agents, powered by Apple container.\n\n\
        Each sandbox is a container (on its own VM)\n\
        with the directory it was created from mounted at the same path.\n\
        The agent's credentials stay on this Mac.\n\
        No file access outside of the current directory unless explicitly mounted.\n\
        Custom network control.",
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
            Without --name, every run creates a new sandbox.\n\
            To continue one, pass its name or UUID (see ls).\n\n\
            The current directory becomes the sandbox's workspace, mounted at the same path.\n\
            The workspace is fixed when the sandbox is created:\n\
            running an existing sandbox from another directory is refused.\n\
            --ro, -p, -v and --network count only then:\n\
            given again with other values, they're ignored with a warning (update changes them).\n\n\
            Attached (the default), an existing sandbox resumes its last session.\n\
            If it's still working on a detached task, you're asked before that task is stopped.\n\n\
            With --detach, the agent works on TASK in the background and the sandbox stops when it's done;\n\
            a sandbox that's already running is refused.\n\n\
            The agent's settings come from this shell's config.\n\
            If it differs from the one the sandbox uses, you're asked which to use.",
        after_help = "Examples:\n  \
            # A new sandbox for this directory\n  \
            container-sandbox run claude\n\n  \
            # Create sandbox \"api\", or continue it (resumes its last session)\n  \
            container-sandbox run claude --name api\n\n  \
            # Create sandbox \"docs\" with the workspace read-only\n  \
            container-sandbox run claude --name docs --ro\n\n  \
            # Work on a task in the background and notify on finish; run --name api again to attach\n  \
            container-sandbox run claude --name api --notify  --detach \"fix the failing tests\"\n\n  \
            # Publish port 3000 in the sandbox at port 8080 on this Mac\n  \
            container-sandbox run claude --name web --publish 8080:3000\n\n  \
            # Mount ~/data read-only at /data, and named volume \"cache\" at /cache\n  \
            container-sandbox run claude --name etl --volume ~/data:/data:ro --volume cache:/cache\n\n  \
            # Let it reach only github.com and its subdomains; deny every other host\n  \
            container-sandbox run claude --name gh --network \"allow:github.com,*.github.com:else-deny\"\n\n  \
            # Ask on this Mac before each connection\n  \
            container-sandbox run claude --name careful --network ask:all"
    )]
    Run {
        #[arg(value_parser = agent_names(), help = "The agent to run")]
        agent: String,
        #[arg(long, help = "Name of the sandbox to create or continue [default: a new UUID]")]
        name: Option<String>,
        #[arg(short, long, value_name = "TASK", help = "Work on TASK in the background instead of attaching")]
        detach: Option<String>,
        #[arg(long, help = "With --detach: show a notification when the task ends")]
        notify: bool,
        #[arg(short, long, value_name = "PORTS", help = "Publish a port: [HOST_IP:]HOST_PORT:CONTAINER_PORT (host IP: 0.0.0.0).\n\
            When the sandbox is created [default: none, no port is published]")]
        publish: Vec<PortMapping>,
        #[arg(short, long, value_name = "VOLUME", help = "Mount a host path or a named volume:\n\
            HOST[:TARGET][:ro] (target: the same path) or NAME:TARGET[:ro].\n\
            When the sandbox is created\n\
            [default: none, nothing outside the workspace is mounted]")]
        volume: Vec<Volume>,
        #[arg(short, long, value_name = "POLICY", help = "The hosts it may reach: ACTION:all or ACTION:HOSTS:else-ACTION,\n\
            ACTION being allow, deny or ask (a dialog on this Mac per connection);\n\
            HOST matches only itself (google.com isn't www.google.com),\n\
            *.HOST only its subdomains: list both for both.\n\
            The agent's own hosts are always allowed.\n\
            When the sandbox is created [default: allow:all, every host]")]
        network: Option<NetworkPolicy>,
        #[arg(long, help = "Remove the sandbox when its agent exits (not when it's stopped)")]
        rm: bool,
        #[arg(short, long, help = "Mount the workspace read-only.\n\
            When the sandbox is created [default: read-write]")]
        ro: bool,
    },
    /// Stop a sandbox without removing it
    #[command(
        long_about = "Stop a sandbox without removing it.\n\n\
            Its state is kept: run it again (run AGENT --name NAME) to continue.",
        after_help = "Example:\n  container-sandbox stop api"
    )]
    Stop {
        #[arg(help = "The sandbox's name, as shown by ls")]
        name: String,
    },
    /// Remove sandboxes, or all of them
    #[command(
        long_about = "Remove sandboxes and their stored credentials.\n\
            Their images stay, so the next run doesn't download them again; prune deletes them.\n\n\
            Kept: the workspace, and the agent's sessions on this Mac.\n\n\
            While a sandbox to remove is running, nothing is removed: that would lose its work in progress.\n\
            --force stops and removes it.",
        after_help = "Examples:\n  container-sandbox rm api\n  container-sandbox rm api web\n  container-sandbox rm --all\n  container-sandbox rm api --force"
    )]
    Rm {
        #[arg(value_name = "NAME", required_unless_present = "all", conflicts_with = "all", help = "The sandboxes' names, as shown by ls")]
        names: Vec<String>,
        #[arg(short, long, help = "Remove every sandbox")]
        all: bool,
        #[arg(short, long, help = "Remove the sandboxes even if they are running")]
        force: bool,
    },
    /// Remove all stopped sandboxes, and the agents' images no container uses
    #[command(long_about = "Remove all stopped sandboxes, as rm does for each,\n\
        then delete the agents' images that no container uses any more.\n\n\
        Running sandboxes are left alone; so are images that aren't an agent's.\n\
        Kept: their workspaces, and the agent's sessions on this Mac.")]
    Prune,
    /// List sandboxes
    Ls,
    /// Show a sandbox's configuration
    #[command(after_help = "Example:\n  container-sandbox inspect api")]
    Inspect {
        #[arg(help = "The sandbox's name, as shown by ls")]
        name: String,
    },
    /// Change a sandbox's workspace access, volumes, ports or network policy
    #[command(
        long_about = "Change a sandbox's workspace access, volumes, ports or network policy.\n\
            Each replaces the sandbox's own as a whole; what isn't given is kept.\n\n\
            The workspace's access and the volumes are built into its container:\n\
            changing them rebuilds it, losing what was installed in it.\n\
            Ports and the network policy apply from its next start.\n\n\
            A running sandbox isn't changed: stop it first, or use --force.",
        after_help = "Examples:\n  container-sandbox update api -p 8080:3000\n  container-sandbox update api -a ro -v ~/data\n  container-sandbox update api -p none\n  container-sandbox update api -n 'allow:github.com,*.github.com:else-deny'"
    )]
    #[command(group = clap::ArgGroup::new("change").required(true).multiple(true))]
    #[command(override_usage = "container-sandbox update [OPTIONS] <NAME>\n       \
        (at least one of --access, --volume, --publish, --network)")]
    Update {
        #[arg(help = "The sandbox's name, as shown by ls")]
        name: String,
        #[arg(short, long, group = "change", help = "How the workspace is mounted\n\
            [default: unchanged]")]
        access: Option<Access>,
        #[arg(short, long, value_name = "VOLUME", group = "change", help = "The volumes, replacing its own: HOST[:TARGET][:ro] or NAME:TARGET[:ro];\n\
            none for no volumes [default: unchanged]")]
        volume: Vec<ValueOrNone<Volume>>,
        #[arg(short, long, value_name = "PORTS", group = "change", help = "The ports, replacing its own: [HOST_IP:]HOST_PORT:CONTAINER_PORT;\n\
            none for no ports [default: unchanged]")]
        publish: Vec<ValueOrNone<PortMapping>>,
        #[arg(short, long, value_name = "POLICY", group = "change", help = "The network policy, replacing its own:\n\
            ACTION:all or ACTION:HOSTS:else-ACTION;\n\
            HOST matches only itself (google.com isn't www.google.com),\n\
            *.HOST only its subdomains: list both for both\n\
            [default: unchanged]")]
        network: Option<NetworkPolicy>,
        #[arg(short, long, help = "Update the sandbox even if it is running")]
        force: bool,
    },
    /// Manage the sandbox daemon
    #[command(long_about = "Manage the sandbox daemon.\n\n\
        There is no need to start or stop the daemon manually.\n\
        Other sandbox commands start it automatically when they need it;\n\
        it exits when no sandbox is running anymore.")]
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
}

/// The subcommands listed under "Management Commands" in help; every other one is under "Sandbox Commands".
const MANAGEMENT_COMMANDS: [&str; 1] = ["daemon"];

impl Command {
    /// `Parser::parse`, with help listing the subcommands in groups: clap has a single heading for all of them.
    pub(crate) fn parse_grouped() -> Self {
        let mut cmd = Self::command();
        let header = *cmd.get_styles().get_header();
        let literal = *cmd.get_styles().get_literal();
        let subcommands: Vec<(String, String)> = cmd
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set())
            .map(|sub| (sub.get_name().to_owned(), sub.get_about().map(ToString::to_string).unwrap_or_default()))
            .collect();
        let width = subcommands.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
        let mut groups = String::new();
        for (heading, management) in [("Sandbox Commands", false), ("Management Commands", true)] {
            groups.push_str(&format!("{header}{heading}:{header:#}\n"));
            for (name, about) in subcommands
                .iter()
                .filter(|(name, _)| MANAGEMENT_COMMANDS.contains(&name.as_str()) == management)
            {
                groups.push_str(&format!("  {literal}{name}{literal:#}{:pad$}  {about}\n", "", pad = width - name.len()));
            }
            groups.push('\n');
        }
        cmd = cmd.help_template(format!(
            "{{before-help}}{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n\
            {groups}{header}Options:{header:#}\n{{options}}{{after-help}}"
        ));
        let matches = cmd.get_matches_mut();
        Self::from_arg_matches(&matches).unwrap_or_else(|e| e.format(&mut cmd).exit())
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum DaemonCommand {
    /// Start the daemon
    Start,
    /// Stop the daemon and the running sandboxes
    #[command(long_about = "Stop the daemon, and the running sandboxes first: they can't work without it.\n\n\
        Their state is kept; run them again to continue.\n\
        The next command starts the daemon again.\n\n\
        While a sandbox is running, nothing is stopped: that would lose its work in progress.\n\
        --force stops it.")]
    Stop {
        #[arg(short, long, help = "Stop the daemon even if sandboxes are running")]
        force: bool,
    },
    /// Show the daemon's status
    Status,
    /// Show the daemon's log
    Logs,
    /// The daemon process, as launchd runs it (its job's `ProgramArguments`); fails when not started
    /// by launchd, which hands it its socket. Hidden: not for the user.
    #[command(hide = true)]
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
