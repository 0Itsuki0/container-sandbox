//! Sandboxes: each one a container, its own internal network, its folders, a registry entry.
//! A sandbox owns them; its container is recreated when gone.
//!
//! - `sandbox_process`: `run`, `inspect`, `update`, `ls`, `stop`, `rm`, `prune`, as the CLI runs them
//! - `setup`: creating a sandbox, recreating its container, its settings and scripts for a run
//! - `registry`: `registry/<name>.json`, one per sandbox
//! - `lock`: one operation at a time per sandbox
//! - `container`: Apple's `container` CLI
//! - `mirror`: the read-only settings mirror
//! - `network_policy`: which hosts a sandbox may reach (`--network`)

pub mod sandbox_process;
pub(crate) mod container;
mod lock;
mod mirror;
mod network_policy;
pub(crate) mod registry;
pub(crate) mod setup;

use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub use network_policy::{NetworkAction, NetworkPolicy};

/// A sandbox, as the registry records it (`registry/<name>.json`): what it is and how it's set up.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Sandbox {
    /// What the user names it (`--name`, default a uuid); its file, network and folders are keyed by it.
    pub(crate) name: String,
    /// Its container's id (`container create --name`): a uuid. The container belongs to the sandbox
    /// and can be recreated, under a new id if this one is taken.
    pub(crate) container_id: String,
    pub(crate) agent: String,
    pub(crate) created: DateTime<Utc>,
    /// The sandbox's last session, resumed by its next run.
    pub(crate) session_id: String,
    /// The host directory mounted at the same path in the container.
    pub(crate) workspace: PathBuf,
    pub(crate) read_only: bool,
    /// The agent's host config dir the sandbox uses (Claude: `CLAUDE_CONFIG_DIR` / `~/.claude`).
    pub(crate) config_home: PathBuf,
    /// Published on this Mac while it runs; read when a run starts.
    pub(crate) ports: Vec<PortMapping>,
    /// The user's mounts (`-v`), built into its container.
    pub(crate) volumes: Vec<Volume>,
    /// Which hosts it may reach (`--network`); read when a run starts, like `ports`.
    pub(crate) network: NetworkPolicy,
    /// Set by `run --rm` for the run in progress: removed when its agent exits by itself (a stop
    /// asked for keeps it). Kept here, not only in the daemon: a restarted daemon still knows.
    pub(crate) remove_after_run: bool,
}

/// A sandbox's name is part of paths (its registry entry, folders, lock) and of its network's name:
/// letters, digits, `.`, `_`, `-`, not starting with `.` (no `..`, no hidden files), at most 100.
pub(crate) fn ensure_valid_name(name: &str) -> anyhow::Result<()> {
    let valid_characters = name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    ensure!(
        !name.is_empty() && name.len() <= 100 && valid_characters && !name.starts_with('.'),
        "invalid sandbox name {name:?}: letters, digits, '.', '_', '-', not starting with '.'"
    );
    Ok(())
}

/// A sandbox's port published on this Mac: while it runs, the daemon relays connections to
/// `host_ip:host_port` to `container_port` in its container. TCP only.
/// Written `[HOST_IP:]HOST_PORT:CONTAINER_PORT`, like `container --publish`; the host IP defaults to
/// `0.0.0.0`, Docker's default (reachable from the network).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortMapping {
    pub(crate) host_ip: IpAddr,
    pub(crate) host_port: u16,
    pub(crate) container_port: u16,
}

impl FromStr for PortMapping {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        let text = match text.split_once('/') {
            Some((ports, "tcp")) => ports,
            Some((_, protocol)) => bail!("only TCP ports are relayed, not {protocol}"),
            None => text,
        };
        let mut parts = text.rsplitn(3, ':');
        let container_port = parts.next().context("no container port")?.parse().context("container port")?;
        let host_port = parts.next().context("expected [HOST_IP:]HOST_PORT:CONTAINER_PORT")?.parse().context("host port")?;
        let host_ip = match parts.next() {
            Some(ip) => ip.parse().context("host IP")?,
            None => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        };
        Ok(Self { host_ip, host_port, container_port })
    }
}

impl fmt::Display for PortMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.host_ip, self.host_port, self.container_port)
    }
}

/// A mount of the user's into the sandbox's container, as `container create -v` takes it: a host
/// path or a named volume (`container volume create`), at `target`. Fixed when the sandbox is
/// created. Written `HOST[:TARGET][:ro]` (the target defaults to the host path: the same path in the
/// container, like the workspace) or `NAME:TARGET[:ro]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    pub(crate) source: VolumeSource,
    pub(crate) target: PathBuf,
    pub(crate) read_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeSource {
    /// A file or folder on this Mac; absolute once resolved (`Volume::resolved`).
    Host(PathBuf),
    /// A named volume.
    Named(String),
}

impl FromStr for Volume {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        let mut parts: Vec<&str> = text.split(':').collect();
        let read_only = match parts.last() {
            Some(&"ro") if parts.len() > 1 => {
                parts.pop();
                true
            }
            _ => false,
        };
        // `-v` separates its fields with colons: none can contain one.
        ensure!(parts.len() <= 2, "expected HOST[:TARGET][:ro] or NAME:TARGET[:ro], a path without colons");
        let source = parts[0];
        ensure!(!source.is_empty(), "no host path or volume name");
        let is_path = source.starts_with(['/', '.', '~']);
        let target = match (parts.get(1), is_path) {
            (Some(target), _) => {
                ensure!(target.starts_with('/'), "target {target} must be an absolute path");
                PathBuf::from(target)
            }
            // The host path's, made absolute with it (`resolved`).
            (None, true) => PathBuf::from(source),
            (None, false) => bail!("volume {source} needs a target: {source}:TARGET"),
        };
        let source = if is_path { VolumeSource::Host(PathBuf::from(source)) } else { VolumeSource::Named(source.to_owned()) };
        Ok(Self { source, target, read_only })
    }
}

impl fmt::Display for Volume {
    /// As given to `-v`, the target left out when it's the host path.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.host_path_at_same_path() {
            Some(path) => write!(f, "{}", path.display())?,
            None => write!(f, "{}", self.container_argument().trim_end_matches(":ro"))?,
        }
        if self.read_only {
            f.write_str(":ro")?;
        }
        Ok(())
    }
}

impl Volume {
    /// With its host path made absolute, from the current directory: `container create` runs in
    /// the daemon, elsewhere. A target that defaulted to the host path follows it.
    pub fn resolved(self) -> anyhow::Result<Self> {
        let VolumeSource::Host(path) = &self.source else { return Ok(self) };
        let expanded = match path.strip_prefix("~") {
            Ok(rest) => std::env::home_dir().context("no home directory")?.join(rest),
            Err(_) => path.clone(),
        };
        let absolute = expanded.canonicalize().with_context(|| format!("{} doesn't exist", path.display()))?;
        let target = if self.target == *path { absolute.clone() } else { self.target };
        Ok(Self { source: VolumeSource::Host(absolute), target, read_only: self.read_only })
    }

    /// Mounted at its own host path: what's in it, a dropped file included, exists at the same path
    /// in the container.
    pub(crate) fn host_path_at_same_path(&self) -> Option<&Path> {
        match &self.source {
            VolumeSource::Host(path) if *path == self.target => Some(path),
            _ => None,
        }
    }

    /// For a named volume: a `start.sh` line giving the agent's user its mount point, if it can't
    /// write there (a new volume's root belongs to root; tested: "Permission denied").
    pub(crate) fn ownership_line(&self) -> Option<String> {
        let VolumeSource::Named(_) = self.source else { return None };
        let target = crate::shell::quote(&self.target.display().to_string());
        Some(format!("[ -w {target} ] || sudo -n chown \"$(id -u):$(id -g)\" {target}\n"))
    }

    /// The `container create -v` argument.
    pub(crate) fn container_argument(&self) -> String {
        let source = match &self.source {
            VolumeSource::Host(path) => path.display().to_string(),
            VolumeSource::Named(name) => name.clone(),
        };
        let mode = if self.read_only { ":ro" } else { "" };
        format!("{source}:{}{mode}", self.target.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_names_are_safe_in_paths() {
        for valid in ["api", "my-app.v2_1", "e52d2ede-4d86-404c-9ae4-53da34183249"] {
            assert!(ensure_valid_name(valid).is_ok(), "{valid}");
        }
        for invalid in ["", ".", "..", "../x", "a/b", ".hidden", "with space", "ü"] {
            assert!(ensure_valid_name(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn parses_port_mappings_like_container_publish() -> anyhow::Result<()> {
        assert_eq!("8080:80".parse::<PortMapping>()?.to_string(), "0.0.0.0:8080:80");
        assert_eq!("127.0.0.1:8080:80/tcp".parse::<PortMapping>()?.to_string(), "127.0.0.1:8080:80");
        assert!("8080:80/udp".parse::<PortMapping>().is_err());
        assert!("80".parse::<PortMapping>().is_err());
        Ok(())
    }

    #[test]
    fn parses_volumes_like_container_v() -> anyhow::Result<()> {
        let same_path: Volume = "/data".parse()?;
        assert_eq!(same_path.target, Path::new("/data"));
        assert_eq!(same_path.host_path_at_same_path(), Some(Path::new("/data")));
        let elsewhere: Volume = "/data:/mnt/data:ro".parse()?;
        assert!(elsewhere.read_only && elsewhere.host_path_at_same_path().is_none());
        assert_eq!(elsewhere.container_argument(), "/data:/mnt/data:ro");
        let named: Volume = "cache:/home/agent/.cache".parse()?;
        assert_eq!(named.source, VolumeSource::Named("cache".into()));
        assert!("cache".parse::<Volume>().is_err(), "a volume needs a target");
        assert!("/a:/b:/c".parse::<Volume>().is_err(), "colons");
        assert!("/a:relative".parse::<Volume>().is_err());
        Ok(())
    }

    #[test]
    fn resolves_a_relative_host_path_and_its_default_target() -> anyhow::Result<()> {
        let volume: Volume = ".".parse()?;
        let here = std::env::current_dir()?.canonicalize()?;
        let resolved = volume.resolved()?;
        assert_eq!(resolved.source, VolumeSource::Host(here.clone()));
        assert_eq!(resolved.target, here);
        Ok(())
    }
}
