//! A sandbox's network policy (`--network`): which hosts the proxy lets it reach. Its agent's
//! credential hosts (`ServiceAuth::intercepted_hosts`) are always reachable, whatever the policy.

use std::fmt;
use std::str::FromStr;

use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};

/// The reserved word for every host.
const ALL: &str = "all";
/// Before the action for the hosts not listed.
const ELSE_PREFIX: &str = "else-";
/// Before a domain: its subdomains, not the domain itself.
const SUBDOMAINS_PREFIX: &str = "*.";

/// What happens to a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkAction {
    Allow,
    Deny,
    /// A dialog on this Mac, for each connection.
    Ask,
}

impl FromStr for NetworkAction {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        Ok(match text {
            "allow" => Self::Allow,
            "deny" => Self::Deny,
            "ask" => Self::Ask,
            _ => bail!("unknown action {text:?}: allow, deny or ask"),
        })
    }
}

impl fmt::Display for NetworkAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Ask => "ask",
        })
    }
}

/// Written `ACTION:all`, or `ACTION:HOSTS:else-ACTION`: the first action for the listed hosts
/// (comma-separated), the `else` one for every other host. A host matches exactly; `*.example.com`
/// matches its subdomains only. Stored as written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum NetworkPolicy {
    All(NetworkAction),
    Listed { hosts: Vec<String>, action: NetworkAction, else_action: NetworkAction },
}

/// `allow:all`: every host, as before there was a policy.
impl Default for NetworkPolicy {
    fn default() -> Self {
        Self::All(NetworkAction::Allow)
    }
}

impl FromStr for NetworkPolicy {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        let format = "expected ACTION:all or ACTION:HOSTS:else-ACTION";
        let (action, rest) = text.split_once(':').context(format)?;
        let action: NetworkAction = action.parse()?;
        if rest == ALL {
            return Ok(Self::All(action));
        }
        let (hosts, else_part) = rest.rsplit_once(':').context(format)?;
        ensure!(hosts != ALL, "ACTION:{ALL} takes no else");
        let else_action: NetworkAction = else_part.strip_prefix(ELSE_PREFIX).context(format)?.parse()?;
        ensure!(else_action != action, "the listed hosts and the others are both {action}: use {action}:{ALL}");
        let hosts = hosts.split(',').map(parse_host).collect::<anyhow::Result<_>>()?;
        Ok(Self::Listed { hosts, action, else_action })
    }
}

/// A listed host: lowercase, letters, digits, `-` and `.`, with an optional leading `*.`.
fn parse_host(text: &str) -> anyhow::Result<String> {
    let host = text.to_ascii_lowercase();
    let name = host.strip_prefix(SUBDOMAINS_PREFIX).unwrap_or(&host);
    ensure!(name != ALL, "{ALL} can't be in a list: use ACTION:{ALL}");
    let valid_characters = name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'));
    ensure!(
        !name.is_empty() && valid_characters,
        "invalid host {text:?}: letters, digits, '-', '.', optionally after '{SUBDOMAINS_PREFIX}'"
    );
    Ok(host)
}

impl fmt::Display for NetworkPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All(action) => write!(f, "{action}:{ALL}"),
            Self::Listed { hosts, action, else_action } => {
                write!(f, "{action}:{}:{ELSE_PREFIX}{else_action}", hosts.join(","))
            }
        }
    }
}

impl TryFrom<String> for NetworkPolicy {
    type Error = anyhow::Error;

    fn try_from(text: String) -> anyhow::Result<Self> {
        text.parse()
    }
}

impl From<NetworkPolicy> for String {
    fn from(policy: NetworkPolicy) -> Self {
        policy.to_string()
    }
}

impl NetworkPolicy {
    /// What happens to a connection to `host`.
    pub(crate) fn action_for(&self, host: &str) -> NetworkAction {
        match self {
            Self::All(action) => *action,
            Self::Listed { hosts, action, else_action } => {
                let host = host.trim_end_matches('.').to_ascii_lowercase();
                if hosts.iter().any(|listed| host_matches(listed, &host)) { *action } else { *else_action }
            }
        }
    }

    /// Fail if a deny or ask list names one of `credential_hosts` (the agent's, always allowed).
    pub(crate) fn ensure_lists_none_of(&self, credential_hosts: &[&str]) -> anyhow::Result<()> {
        let Self::Listed { hosts, action, .. } = self else { return Ok(()) };
        if *action == NetworkAction::Allow {
            return Ok(());
        }
        for credential_host in credential_hosts {
            if let Some(listed) = hosts.iter().find(|listed| host_matches(listed, credential_host)) {
                let named = if listed == credential_host { listed.clone() } else { format!("{listed} ({credential_host})") };
                bail!("{named} is the agent's credential host: always allowed, so not in a {action} list");
            }
        }
        Ok(())
    }
}

/// Whether listed host `listed` matches `host` (lowercase).
fn host_matches(listed: &str, host: &str) -> bool {
    match listed.strip_prefix(SUBDOMAINS_PREFIX) {
        Some(domain) => host.strip_suffix(domain).is_some_and(|sub| sub.len() > 1 && sub.ends_with('.')),
        None => host == listed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_writes_policies() -> anyhow::Result<()> {
        for text in ["allow:all", "deny:all", "ask:all", "allow:google.com,*.github.com:else-deny", "deny:evil.com:else-ask"] {
            assert_eq!(text.parse::<NetworkPolicy>()?.to_string(), text);
        }
        assert_eq!("allow:GitHub.com:else-deny".parse::<NetworkPolicy>()?.to_string(), "allow:github.com:else-deny");
        for invalid in [
            "allow",
            "allow:",
            "permit:all",
            "allow:all:else-deny",
            "allow:a.com:else-allow",
            "allow:a.com:deny",
            "allow:a.com",
            "allow:a.com,,b.com:else-deny",
            "allow:a:b.com:else-deny",
            "allow:a*.com:else-deny",
            "allow:*.:else-deny",
        ] {
            assert!(invalid.parse::<NetworkPolicy>().is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn matches_hosts_exactly_and_subdomains_with_a_star() -> anyhow::Result<()> {
        let policy: NetworkPolicy = "allow:github.com,*.npmjs.org:else-deny".parse()?;
        assert_eq!(policy.action_for("github.com"), NetworkAction::Allow);
        assert_eq!(policy.action_for("GitHub.com."), NetworkAction::Allow);
        assert_eq!(policy.action_for("api.github.com"), NetworkAction::Deny);
        assert_eq!(policy.action_for("registry.npmjs.org"), NetworkAction::Allow);
        assert_eq!(policy.action_for("npmjs.org"), NetworkAction::Deny);
        assert_eq!(policy.action_for("evilnpmjs.org"), NetworkAction::Deny);
        assert_eq!(NetworkPolicy::default().action_for("anything.com"), NetworkAction::Allow);
        Ok(())
    }

    #[test]
    fn refuses_listing_a_credential_host_to_deny_or_ask() -> anyhow::Result<()> {
        let hosts = ["api.anthropic.com"];
        assert!("deny:api.anthropic.com:else-allow".parse::<NetworkPolicy>()?.ensure_lists_none_of(&hosts).is_err());
        assert!("ask:*.anthropic.com:else-allow".parse::<NetworkPolicy>()?.ensure_lists_none_of(&hosts).is_err());
        assert!("allow:api.anthropic.com:else-deny".parse::<NetworkPolicy>()?.ensure_lists_none_of(&hosts).is_ok());
        assert!("deny:all".parse::<NetworkPolicy>()?.ensure_lists_none_of(&hosts).is_ok());
        Ok(())
    }
}
