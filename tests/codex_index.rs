use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn request(server: &mut Server, id: u64, method: &str, params: Value) -> Result<Value> {
    let input = server.0.stdin.as_mut().context("missing stdin")?;
    writeln!(
        input,
        "{}",
        json!({"id": id, "method": method, "params": params})
    )?;
    input.flush()?;
    // Read through the newline without buffering subsequent responses.
    let mut output = BufReader::new(server.0.stdout.as_mut().context("missing stdout")?);
    loop {
        let mut line = String::new();
        if output.read_line(&mut line)? == 0 {
            bail!("Codex exited before responding to {method}");
        }
        let response: Value = serde_json::from_str(&line)?;
        if response["id"] == id {
            if let Some(error) = response.get("error") {
                bail!("{method}: {error}");
            }
            return Ok(response["result"].clone());
        }
    }
}

#[test]
#[ignore = "requires an installed codex executable; exercises the real Codex thread index"]
fn new_sync_appears_in_an_already_running_servers_database_only_list() -> Result<()> {
    let home = tempfile::tempdir()?;
    let claude_home = tempfile::tempdir()?;
    let workspace = tempfile::tempdir()?;
    let workspace = workspace.path().canonicalize()?;
    let project: String = workspace
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let project = claude_home.path().join("projects").join(project);
    fs::create_dir_all(&project)?;
    let source = uuid::Uuid::new_v4().to_string();
    fs::write(
        project.join(format!("{source}.jsonl")),
        format!(
            "{}\n",
            json!({
                "type": "user", "uuid": "user-1", "parentUuid": null,
                "sessionId": source, "cwd": workspace,
                "message": {"role": "user", "content": "index regression test"}
            })
        ),
    )?;

    let mut server = Server(
        Command::new("codex")
            .args(["app-server", "--stdio"])
            .env("CODEX_HOME", home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    request(
        &mut server,
        1,
        "initialize",
        json!({
            "clientInfo": {"name": "sync-index-test", "version": "0.1.0"},
            "capabilities": {"experimentalApi": true}
        }),
    )?;
    let list_params = json!({"useStateDbOnly": true, "currentAccountOnly": true, "limit": 100});
    let before = request(&mut server, 2, "thread/list", list_params.clone())?;
    assert_eq!(before["data"], json!([]));

    let output = Command::new(env!("CARGO_BIN_EXE_sync-session"))
        .env("CODEX_HOME", home.path())
        .env("CLAUDE_CONFIG_DIR", claude_home.path())
        .current_dir(&workspace)
        .args(["--from", &format!("claude:{source}"), "--to", "codex:new"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    let id = stdout
        .trim()
        .rsplit("codex:")
        .next()
        .context("missing session ID")?;
    uuid::Uuid::parse_str(id)?;

    // No resume, thread/read, or filesystem scan in this observer process.
    let after = request(&mut server, 3, "thread/list", list_params)?;
    assert!(
        after["data"]
            .as_array()
            .context("missing threads")?
            .iter()
            .any(|thread| thread["id"] == id && thread["preview"] == "index regression test")
    );
    Ok(())
}
