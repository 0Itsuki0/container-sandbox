mod cli;

use std::net::Ipv4Addr;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use cli::Cli;
use container_sandbox::agent;
use container_sandbox::egress::{Egress, Subnet};
use container_sandbox::registry::{self, Sandbox};

const SANDBOX_ID: &str = "default";
/// Fixed like sbx's proxy; filtered to the container network so the LAN can't use it.
const PROXY_BIND: &str = "0.0.0.0:3128";
const CONTAINER_SUBNET: Subnet = Subnet {
    network: Ipv4Addr::new(192, 168, 65, 0),
    prefix: 24,
};
/// The proxy as the container sees it: the Mac on the `default` container network.
const PROXY_URL: &str = "http://192.168.65.1:3128";
/// Where the per-run CA is mounted in the container.
const MOUNT: &str = "/mnt/container-sandbox";

// Maybe forwarding all additional arguments directly to container, such as app storage and etc.
fn main() -> Result<()> {
    // let _cli = Cli::parse();

    let agent = "claude";
    // Some: API key mode. None: OAuth (`/login` in the container, kept in Keychain).
    let api_key: Option<&str> = None;

    let provider = agent::get(agent, api_key).with_context(|| format!("unsupported agent: {agent}"))?;
    let egress = Egress::start(vec![provider.clone()], PROXY_BIND.parse()?, CONTAINER_SUBNET, SANDBOX_ID)?;
    // After `start`: the provider now holds the credential Keychain kept, if any.
    let script = provider.startup_script();
    let files = tempfile::tempdir()?;
    std::fs::write(files.path().join("ca.pem"), egress.ca_cert_pem())?;

    registry::add(Sandbox {
        id: SANDBOX_ID.into(),
        agent: agent.into(),
        container_id: SANDBOX_ID.into(),
    })?;
    let mount = format!("{}:{MOUNT}", files.path().display());
    let status = std::process::Command::new("container")
        .args(["run", "-it", "--rm", "--name", SANDBOX_ID, "-v", &mount])
        .args(["-e", &format!("HTTPS_PROXY={PROXY_URL}")])
        .args(["-e", &format!("HTTP_PROXY={PROXY_URL}")])
        .args(["-e", &format!("https_proxy={PROXY_URL}")])
        .args(["-e", &format!("http_proxy={PROXY_URL}")])
        .args(["-e", &format!("NODE_EXTRA_CA_CERTS={MOUNT}/ca.pem")])
        .args(["--entrypoint", "sh", provider.image(), "-c", &script])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status()
        .context("failed to run `container`");
    // `process::exit` skips destructors: clean up first.
    registry::remove(SANDBOX_ID)?;
    drop(egress);
    drop(files);
    let status = status?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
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
