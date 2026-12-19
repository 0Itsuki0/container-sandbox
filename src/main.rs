mod cli;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use cli::Cli;
use container_sandbox::daemon::{self, CONTAINER_MOUNT_DIR, OPEN_URL_PORT, PROXY_PORT};
use container_sandbox::paths;

const SANDBOX_ID: &str = "default";

// Maybe forwarding all additional arguments directly to container, such as app storage and etc.
fn main() -> Result<()> {
    // let _cli = Cli::parse();
    if std::env::args().nth(1).as_deref() == Some("daemon") {
        return daemon::run();
    }

    let agent = "claude";
    // Some: API key mode. None: OAuth (`/login` in the container, kept in Keychain).
    let api_key: Option<&str> = None;

    // Kept until the container exits: dropping it tells the daemon to tear the sandbox down.
    let open = || daemon::open_session(daemon::connect_or_start_daemon()?, SANDBOX_ID, agent, api_key);
    // Once more if it fails: a daemon exiting after its last session can drop this connection.
    let session = open().or_else(|_| open())?;
    let container = &session.container;
    let proxy = format!("http://{}:{PROXY_PORT}", container.gateway);
    let open_url = format!("http://{}:{OPEN_URL_PORT}", container.gateway);
    let mount = format!("{}:{CONTAINER_MOUNT_DIR}", paths::mount_dir()?.display());
    // `xdg-open` on PATH; also set as BROWSER below.
    let script = format!("export PATH={CONTAINER_MOUNT_DIR}/bin:$PATH\n{}", container.startup_script);

    let status = std::process::Command::new("container")
        .args(["run", "-it", "--rm", "--name", SANDBOX_ID])
        .args(["--network", &container.network, "--cap-drop", "NET_RAW", "-v", &mount])
        .args(["-e", &format!("HTTPS_PROXY={proxy}")])
        .args(["-e", &format!("HTTP_PROXY={proxy}")])
        .args(["-e", &format!("https_proxy={proxy}")])
        .args(["-e", &format!("http_proxy={proxy}")])
        .args(["-e", &format!("NODE_EXTRA_CA_CERTS={CONTAINER_MOUNT_DIR}/ca.pem")])
        .args(["-e", &format!("BROWSER={CONTAINER_MOUNT_DIR}/bin/xdg-open")])
        .args(["-e", &format!("CONTAINER_SANDBOX_OPEN_URL={open_url}")])
        .args(["--entrypoint", "sh", &container.image, "-c", &script])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status()
        .context("failed to run `container`");
    // `process::exit` skips destructors: end the session first.
    drop(session);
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
