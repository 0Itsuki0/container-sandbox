use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use serde_json::json;

use super::{AgentProvider, Mount, StartMode};
use crate::shell::quote;
use crate::egress::{
    Claude, PLACEHOLDER_ACCESS_TOKEN, PLACEHOLDER_REFRESH_TOKEN, RealCredential, ServiceAuth,
};

/// Claude asks once whether to use a detected key, like on the host; the proxy sets the real one.
const PLACEHOLDER_API_KEY: &str = "sk-ant-api03-proxy-managed";
/// Claude's config dir in the container: set explicitly by `startup_script` (not left to the
/// image's `HOME` / `CLAUDE_CONFIG_DIR`), so it's where `setting_mounts` puts things.
const CONTAINER_CONFIG_DIR: &str = "/home/agent/.claude";
/// Shared read-only, from the host's `~/.claude`. Read-only because the host's Claude loads them too,
/// outside the sandbox: plugins and skills can carry hooks (shell commands), and `CLAUDE.md`, rules,
/// agents, commands, skills and output styles are instructions. Writable, a prompt-injected agent could run code on
/// the Mac, or steer the host's Claude.
/// Not `~/.claude.json`, `history.jsonl`, `ide/`, …: host state, secrets, macOS binaries.
const READ_ONLY_SETTINGS: [&str; 8] =
    ["CLAUDE.md", "rules", "settings.json", "agents", "commands", "skills", "output-styles", "plugins"];
/// Shared read-write, from the host's `~/.claude`: under it, only the workspace's own folder
/// (`project_dir_name`), its sessions.
const PROJECTS_DIR: &str = "projects";

impl AgentProvider for Claude {
    fn image(&self) -> &'static str {
        "docker.io/sbx/claude:latest"
    }

    fn startup_script(&self, mode: &StartMode) -> String {
        let mut script = format!("export CLAUDE_CONFIG_DIR={CONTAINER_CONFIG_DIR}\n");
        // Placeholders only, so writing them inline exposes nothing.
        match self.credential() {
            Some(RealCredential::ApiKey(_)) => {
                script.push_str(&format!("export ANTHROPIC_API_KEY={PLACEHOLDER_API_KEY}\n"));
            }
            Some(oauth) => {
                if let Some(content) = credentials_file(&oauth) {
                    script.push_str(&format!(
                        "mkdir -p \"$CLAUDE_CONFIG_DIR\" && cat > \"$CLAUDE_CONFIG_DIR/.credentials.json\" <<'EOF'\n{content}\nEOF\n"
                    ));
                }
            }
            None => {}
        }
        // Attached only: files dropped into the terminal, fetched from the Mac before the prompt runs.
        // Inline, on top of the user's settings (theirs are a read-only mirror).
        let command = r#"sh -c 'command -v python3 >/dev/null 2>&1 && exec python3 "$1" || exec python "$1"' _ "$CONTAINER_SANDBOX_HOST_PATHS_HOOK""#;
        let settings = json!({"hooks": {"UserPromptSubmit": [{"hooks": [
            {"type": "command", "command": command, "timeout": 130}
        ]}]}});
        let hook = format!(" --settings {}", quote(&settings.to_string()));
        let args = match mode {
            StartMode::Interactive { session_id } => {
                format!(" --session-id {}{hook}", quote(session_id))
            }
            StartMode::Resume { session_id } => format!(" --resume {}{hook}", quote(session_id)),
            StartMode::Detached { prompt, session_id } => {
                format!(" -p --session-id {} -- {}", quote(session_id), quote(prompt))
            }
        };
        script.push_str(&format!("exec claude --dangerously-skip-permissions{args}"));
        script
    }

    /// `CLAUDE_CONFIG_DIR` if set (as Claude honours it), else `~/.claude`.
    fn config_home(&self) -> Result<PathBuf> {
        if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
            return Ok(dir.into());
        }
        let home = std::env::home_dir()
            .context("could not determine the home directory; set CLAUDE_CONFIG_DIR")?;
        Ok(home.join(".claude"))
    }

    /// If a path doesn't exist on host machine
    /// - read-only mount: will be removed by Mirror (daemon): mirror::sync.
    /// - read/write: an empty folder will be created on the host by repoint_mount_sources (src/daemon/sandbox.rs:479)
    fn setting_mounts(&self, config_home: &Path, workspace: &Path) -> Vec<Mount> {
        let host = config_home;
        let container = Path::new(CONTAINER_CONFIG_DIR);
        let mut mounts: Vec<Mount> = READ_ONLY_SETTINGS
            .iter()
            .map(|name| Mount {
                host: host.join(name),
                container: container.join(name),
                read_only: true,
            })
            .collect();
        // Same folder name on both sides (the workspace has the same path):
        // a session started in the sandbox resumes on the host, and the other way round.
        let project = Path::new(PROJECTS_DIR).join(project_dir_name(workspace));
        mounts.push(Mount {
            host: host.join(&project),
            container: container.join(&project),
            read_only: false,
        });
        mounts
    }

    fn session_exists(&self, config_home: &Path, workspace: &Path, session_id: &str) -> bool {
        config_home
            .join(PROJECTS_DIR)
            .join(project_dir_name(workspace))
            .join(format!("{session_id}.jsonl"))
            .is_file()
    }
}

/// Claude's folder name for a project under `~/.claude/projects`: every UTF-16 unit that isn't
/// an ASCII letter or digit becomes `-` (Claude is JavaScript; `/tmp/a.b_c d` → `-tmp-a-b-c-d`, tested).
fn project_dir_name(path: &Path) -> String {
    path.to_string_lossy()
        .encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => char::from(byte),
            _ => '-',
        })
        .collect()
}

/// `.credentials.json` (in the config dir) for an OAuth credential: placeholders, real expiry and scopes.
fn credentials_file(cred: &RealCredential) -> Option<String> {
    let RealCredential::OAuth { expires_at, scopes, .. } = cred else {
        return None;
    };
    let expires_at = expires_at.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
    let file = json!({
        "claudeAiOauth": {
            "accessToken": PLACEHOLDER_ACCESS_TOKEN,
            "refreshToken": PLACEHOLDER_REFRESH_TOKEN,
            "expiresAt": expires_at,
            "scopes": scopes,
        }
    });
    Some(file.to_string())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::Value;

    use super::*;
    use crate::agent::get;
    use crate::egress::Secret;

    fn oauth() -> RealCredential {
        RealCredential::OAuth {
            access_token: Secret("real-access".into()),
            refresh_token: Secret("real-refresh".into()),
            expires_at: UNIX_EPOCH + Duration::from_secs(1_000),
            scopes: vec!["user:inference".into()],
        }
    }

    #[test]
    fn oauth_file_holds_placeholders_and_real_expiry() {
        let json: Value = serde_json::from_str(&credentials_file(&oauth()).unwrap()).unwrap();
        assert_eq!(json["claudeAiOauth"]["accessToken"], PLACEHOLDER_ACCESS_TOKEN);
        assert_eq!(json["claudeAiOauth"]["refreshToken"], PLACEHOLDER_REFRESH_TOKEN);
        assert_eq!(json["claudeAiOauth"]["expiresAt"], 1_000_000);
    }

    #[test]
    fn api_key_mode_exports_a_placeholder_key() {
        let script = Claude::new(Some("real-key")).startup_script(&StartMode::Interactive { session_id: "s" });
        assert!(script.starts_with(&format!(
            "export CLAUDE_CONFIG_DIR=/home/agent/.claude\nexport ANTHROPIC_API_KEY={PLACEHOLDER_API_KEY}\n"
        )));
        assert!(!script.contains("real-key"));
    }

    #[test]
    fn oauth_mode_writes_credentials_file_then_execs_claude() {
        let claude = Claude::new(None);
        claude.set_credential(oauth());
        let script = claude.startup_script(&StartMode::Interactive { session_id: "s" });
        assert!(script.starts_with(
            "export CLAUDE_CONFIG_DIR=/home/agent/.claude\nmkdir -p \"$CLAUDE_CONFIG_DIR\" && cat > \"$CLAUDE_CONFIG_DIR/.credentials.json\" <<'EOF'\n"
        ));
        assert!(!script.contains("real-access"));
        assert!(script.contains("\nEOF\nexec claude --dangerously-skip-permissions --session-id 's' --settings "));
    }

    #[test]
    fn without_credential_only_execs_claude() {
        let script = Claude::new(None).startup_script(&StartMode::Interactive { session_id: "s" });
        assert!(script.starts_with(
            "export CLAUDE_CONFIG_DIR=/home/agent/.claude\nexec claude --dangerously-skip-permissions --session-id 's' --settings "
        ));
    }

    #[test]
    fn modes_pick_claude_arguments() {
        let claude = Claude::new(None);
        let resume = claude.startup_script(&StartMode::Resume { session_id: "abc" });
        assert!(resume.contains("exec claude --dangerously-skip-permissions --resume 'abc' --settings "));
        let detached = claude.startup_script(&StartMode::Detached { prompt: "fix it's bug", session_id: "abc" });
        assert!(detached.ends_with(r"-p --session-id 'abc' -- 'fix it'\''s bug'"));
        assert!(!detached.contains("--settings"), "no prompt hook for detached runs");
    }

    #[test]
    fn attached_modes_register_the_prompt_hook() {
        let script = Claude::new(None).startup_script(&StartMode::Interactive { session_id: "s" });
        let output = std::process::Command::new("sh")
            .args(["-c", &format!("printf %s {}", script.split(" --settings ").nth(1).unwrap())])
            .output()
            .unwrap();
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        let command = json["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"].as_str().unwrap();
        assert!(command.ends_with(r#"_ "$CONTAINER_SANDBOX_HOST_PATHS_HOOK""#));
    }

    #[test]
    fn project_dir_name_matches_claude() {
        assert_eq!(project_dir_name(Path::new("/tmp/a.b_c d")), "-tmp-a-b-c-d");
        assert_eq!(
            project_dir_name(Path::new("/Users/itsuki/Desktop/container-sandbox")),
            "-Users-itsuki-Desktop-container-sandbox"
        );
    }

    #[test]
    fn setting_mounts_share_settings_read_only_and_the_project_read_write() -> Result<()> {
        let host = Path::new("/Users/me/.claude");
        let mounts = Claude::new(None).setting_mounts(host, Path::new("/Users/me/app"));
        let read_only: Vec<_> = mounts.iter().filter(|m| m.read_only).map(|m| m.container.clone()).collect();
        assert_eq!(read_only.len(), 8);
        assert!(read_only.contains(&Path::new("/home/agent/.claude/settings.json").to_path_buf()));
        let project = mounts.iter().find(|m| !m.read_only).unwrap();
        assert_eq!(project.host, host.join("projects/-Users-me-app"));
        assert_eq!(project.container, Path::new("/home/agent/.claude/projects/-Users-me-app"));
        Ok(())
    }

    #[test]
    fn session_exists_looks_in_the_project_folder() -> Result<()> {
        let home = tempfile::tempdir()?;
        let workspace = Path::new("/Users/me/app");
        let project = home.path().join("projects/-Users-me-app");
        std::fs::create_dir_all(&project)?;
        std::fs::write(project.join("abc.jsonl"), "{}")?;
        let claude = Claude::new(None);
        assert!(claude.session_exists(home.path(), workspace, "abc"));
        assert!(!claude.session_exists(home.path(), workspace, "other"));
        Ok(())
    }

    #[test]
    fn get_makes_a_fresh_agent_each_time() {
        assert!(get("claude", Some("key")).unwrap().credential().is_some());
        assert!(get("claude", None).unwrap().credential().is_none());
        assert!(get("codex", None).is_none());
    }
}
