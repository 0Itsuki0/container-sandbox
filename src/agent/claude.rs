use serde_json::json;
use std::time::UNIX_EPOCH;

use super::AgentProvider;
use crate::egress::{
    Claude, PLACEHOLDER_ACCESS_TOKEN, PLACEHOLDER_REFRESH_TOKEN, RealCredential, ServiceAuth,
};

const PLACEHOLDER_API_KEY: &str = "proxy-managed";

impl AgentProvider for Claude {
    fn image(&self) -> &'static str {
        "docker.io/sbx/claude:latest"
    }

    fn startup_script(&self) -> String {
        let mut script = String::new();
        // Placeholders only, so writing them inline exposes nothing.
        if let Some((path, content)) = self.credential().as_ref().and_then(placeholder_file) {
            script = format!("mkdir -p ~/.claude && cat > ~/{path} <<'EOF'\n{content}\nEOF\n");
        }
        script.push_str("exec claude --dangerously-skip-permissions");
        script
    }
}

/// The file that puts Claude in `cred`'s auth mode: path under home, content.
fn placeholder_file(cred: &RealCredential) -> Option<(&'static str, String)> {
    match cred {
        // Key mode without a prompt; the proxy sets the real `x-api-key`.
        RealCredential::ApiKey(_) => {
            let file = json!({ "apiKeyHelper": format!("echo {PLACEHOLDER_API_KEY}") });
            Some((".claude/settings.json", file.to_string()))
        }
        RealCredential::OAuth { expires_at, scopes, .. } => {
            let expires_at = expires_at.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
            let file = json!({
                "claudeAiOauth": {
                    "accessToken": PLACEHOLDER_ACCESS_TOKEN,
                    "refreshToken": PLACEHOLDER_REFRESH_TOKEN,
                    "expiresAt": expires_at,
                    "scopes": scopes,
                }
            });
            Some((".claude/.credentials.json", file.to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use anyhow::{Context, Result};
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
    fn oauth_placeholder_holds_placeholders_and_real_expiry() -> Result<()> {
        let (path, content) = placeholder_file(&oauth()).context("no file")?;
        assert_eq!(path, ".claude/.credentials.json");
        let json: Value = serde_json::from_str(&content)?;
        assert_eq!(json["claudeAiOauth"]["accessToken"], PLACEHOLDER_ACCESS_TOKEN);
        assert_eq!(json["claudeAiOauth"]["refreshToken"], PLACEHOLDER_REFRESH_TOKEN);
        assert_eq!(json["claudeAiOauth"]["expiresAt"], 1_000_000);
        Ok(())
    }

    #[test]
    fn api_key_placeholder_is_api_key_helper() -> Result<()> {
        let claude = Claude::new(Some("real-key"));
        let script = claude.startup_script();
        assert!(script.starts_with("mkdir -p ~/.claude && cat > ~/.claude/settings.json <<'EOF'\n"));
        assert!(script.contains(r#"{"apiKeyHelper":"echo proxy-managed"}"#));
        assert!(!script.contains("real-key"));
        Ok(())
    }

    #[test]
    fn startup_script_writes_placeholder_then_execs_claude() {
        let claude = Claude::new(None);
        claude.set_credential(oauth());
        let script = claude.startup_script();
        assert!(script.starts_with("mkdir -p ~/.claude && cat > ~/.claude/.credentials.json <<'EOF'\n"));
        assert!(script.contains(PLACEHOLDER_ACCESS_TOKEN));
        assert!(!script.contains("real-access"));
        assert!(script.ends_with("\nEOF\nexec claude --dangerously-skip-permissions"));
    }

    #[test]
    fn startup_script_without_credential_only_execs_claude() {
        let claude = Claude::new(None);
        assert_eq!(claude.startup_script(), "exec claude --dangerously-skip-permissions");
    }

    #[test]
    fn get_makes_a_fresh_agent_each_time() {
        let first = get("claude", Some("key")).unwrap();
        let second = get("claude", None).unwrap();
        assert!(first.credential().is_some());
        assert!(second.credential().is_none());
        assert!(get("codex", None).is_none());
    }
}
