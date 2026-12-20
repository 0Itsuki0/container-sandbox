//! Sandboxes: each one a container, its own internal network, its folders, a registry entry.
//! A sandbox owns them; its container is recreated when gone.
//!
//! - `sandbox_process`: `run`, `ls`, `stop`, `rm`, `prune`, `port`, as the CLI runs them
//! - `setup`: creating a sandbox, recreating its container, its settings and scripts for a run
//! - `registry`: `sandboxes.json`
//! - `lock`: one operation at a time per sandbox
//! - `container`: Apple's `container` CLI
//! - `mirror`: the read-only settings mirror

pub mod sandbox_process;
pub(crate) mod container;
mod lock;
mod mirror;
pub(crate) mod registry;
pub(crate) mod setup;

use std::fmt;
use std::net::{IpAddr, Ipv4Addr};
use std::str::FromStr;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_port_mappings_like_container_publish() -> anyhow::Result<()> {
        assert_eq!("8080:80".parse::<PortMapping>()?.to_string(), "0.0.0.0:8080:80");
        assert_eq!("127.0.0.1:8080:80/tcp".parse::<PortMapping>()?.to_string(), "127.0.0.1:8080:80");
        assert!("8080:80/udp".parse::<PortMapping>().is_err());
        assert!("80".parse::<PortMapping>().is_err());
        Ok(())
    }
}
