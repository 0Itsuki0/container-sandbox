use anyhow::Result;
use std::process::Command;

#[test]
fn rejects_matching_agents_before_accessing_history() -> Result<()> {
    let output = Command::new(env!("CARGO_BIN_EXE_sync-session"))
        .args(["--from", "codex:source", "--to", "codex:new"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("source and destination agents must be different"));
    Ok(())
}

#[test]
fn rejects_unsupported_agents() -> Result<()> {
    for (source, destination, expected) in [
        (
            "unknown:source",
            "codex",
            "unsupported source agent: unknown",
        ),
        (
            "codex:source",
            "unknown",
            "unsupported destination agent: unknown",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_sync-session"))
            .args(["--from", source, "--to", destination])
            .output()?;
        assert!(!output.status.success());
        assert!(String::from_utf8(output.stderr)?.contains(expected));
    }
    Ok(())
}

#[test]
fn displays_usage() -> Result<()> {
    let usage = "Usage: sync [OPTIONS] --from <AGENT:SESSION> --to <AGENT[:SESSION]>";
    for args in [vec!["--help"], vec![]] {
        let output = Command::new(env!("CARGO_BIN_EXE_sync-session"))
            .args(&args)
            .output()?;
        if args.is_empty() {
            assert_eq!(output.status.code(), Some(2));
            let error = String::from_utf8(output.stderr)?;
            assert!(error.contains("Usage: sync --from <AGENT:SESSION> --to <AGENT[:SESSION]>"));
        } else {
            assert!(output.status.success());
            let help = String::from_utf8(output.stdout)?;
            assert!(help.contains(usage));
            assert!(help.contains("--workspace <PATH>"));
            assert!(!help.contains("<session id or name>"));
            assert!(!help.contains("<path to workspace>"));
        }
    }
    Ok(())
}
