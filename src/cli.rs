use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

const AGENT_SUPPORTED: &str = "
Agents supported:
- `codex`
- `claude` for claude code";

#[derive(Debug, Parser)]
#[command(
    name = "sync-session",
    bin_name = "sync-session",
    version,
    author="itsuki",
    about = "Sync session history between multiple agents to switch from one agent to another without losing the current conversation."
)]
pub(crate) struct Cli {
    /// Source agent and session ID or name (both required).
    #[arg(
        short = 'f',
        long,
        value_name = "AGENT:SESSION",
        value_parser = parse_from,
        help=format!("Source agent and session ID or name (both required).{AGENT_SUPPORTED}")
    )]
    pub(crate) from: SessionTarget,

    /// Destination agent and session ID or name; omit the session or use `new` for a new session.
    #[arg(
        short = 't',
        long,
        value_name = "AGENT[:SESSION]",
        value_parser = parse_to,
        help=format!("Destination agent and session ID or name.\nSpecify a session ID or name to overwrite existing, or\nomit the session or use `new` for a new session.{AGENT_SUPPORTED}")
    )]
    pub(crate) to: SessionTarget,

    /// Workspace path (defaults to the current working directory).
    #[arg(short = 'd', long, value_name = "PATH")]
    pub(crate) workspace: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub(crate) struct SessionTarget {
    pub(crate) agent: String,
    pub(crate) session: Option<String>,
}

fn parse_from(value: &str) -> Result<SessionTarget, String> {
    let (agent, session) = value.split_once(':').ok_or("expected AGENT:SESSION")?;
    if agent.is_empty() || session.is_empty() {
        return Err("both agent and session are required".into());
    }
    Ok(SessionTarget {
        agent: agent.into(),
        session: Some(session.into()),
    })
}

fn parse_to(value: &str) -> Result<SessionTarget, String> {
    let (agent, session) = match value.split_once(':') {
        Some((agent, session)) => (agent, Some(session)),
        None => (value, None),
    };
    if agent.is_empty() {
        return Err("agent is required".into());
    }
    Ok(SessionTarget {
        agent: agent.into(),
        session: session
            .filter(|session| !session.is_empty() && *session != "new")
            .map(String::from),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_long_flags() -> Result<()> {
        let cli = Cli::try_parse_from([
            "sync",
            "--from",
            "claude:source session",
            "--to",
            "codex:target-id",
            "--workspace",
            "/tmp/workspace",
        ])?;
        assert_eq!(cli.from.agent, "claude");
        assert_eq!(cli.from.session.as_deref(), Some("source session"));
        assert_eq!(cli.to.agent, "codex");
        assert_eq!(cli.to.session.as_deref(), Some("target-id"));
        assert_eq!(cli.workspace, Some(PathBuf::from("/tmp/workspace")));
        Ok(())
    }

    #[test]
    fn parses_short_flags() -> Result<()> {
        let cli = Cli::try_parse_from([
            "sync",
            "-f",
            "claude:source",
            "-t",
            "codex:target",
            "-d",
            ".",
        ])?;
        assert_eq!(cli.from.session.as_deref(), Some("source"));
        assert_eq!(cli.to.session.as_deref(), Some("target"));
        assert_eq!(cli.workspace, Some(PathBuf::from(".")));
        Ok(())
    }

    #[test]
    fn accepts_new_destination_sessions() -> Result<()> {
        for destination in ["codex", "codex:", "codex:new"] {
            let cli = Cli::try_parse_from(["sync", "-f", "claude:source", "-t", destination])?;
            assert_eq!(cli.to.agent, "codex");
            assert_eq!(cli.to.session, None);
        }
        Ok(())
    }

    #[test]
    fn accepts_relative_and_absolute_workspace_paths() -> Result<()> {
        let absolute = std::env::temp_dir();
        for path in [PathBuf::from("."), PathBuf::from("../workspace"), absolute] {
            let cli = Cli::try_parse_from([
                "sync",
                "-f",
                "claude:source",
                "-t",
                "codex",
                "-d",
                path.to_str().unwrap(),
            ])?;
            assert_eq!(cli.workspace, Some(path));
        }
        Ok(())
    }

    #[test]
    fn leaves_omitted_workspace_for_current_directory_resolution() -> Result<()> {
        let cli = Cli::try_parse_from(["sync", "-f", "claude:source", "-t", "codex"])?;
        assert_eq!(cli.workspace, None);
        Ok(())
    }

    #[test]
    fn rejects_incomplete_sources() {
        for source in ["", "claude", "claude:", ":source"] {
            assert!(Cli::try_parse_from(["sync", "-f", source, "-t", "codex"]).is_err());
        }
    }

    #[test]
    fn rejects_destinations_without_an_agent() {
        for destination in ["", ":", ":new", ":target"] {
            assert!(
                Cli::try_parse_from(["sync", "-f", "claude:source", "-t", destination]).is_err()
            );
        }
    }

    #[test]
    fn requires_source_and_destination() {
        for args in [
            vec!["sync"],
            vec!["sync", "-f", "claude:source"],
            vec!["sync", "-t", "codex"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }
}
