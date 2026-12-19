mod cli;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use cli::Cli;

fn main() -> Result<()> {
    let _cli = Cli::parse();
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
