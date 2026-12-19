use serde_json::json;
use std::time::UNIX_EPOCH;

use super::{AgentProvider, StartMode};
use crate::egress::{
    Claude, PLACEHOLDER_ACCESS_TOKEN, PLACEHOLDER_REFRESH_TOKEN, RealCredential, ServiceAuth,
};

/// Claude asks once whether to use a detected key, like on the host; the proxy sets the real one.
const PLACEHOLDER_API_KEY: &str = "sk-ant-api03-proxy-managed";

impl AgentProvider for Claude {
    fn image(&self) -> &'static str {
        "docker.io/sbx/claude:latest"
    }

    fn startup_script(&self, mode: &StartMode) -> String {
        // Placeholders only, so writing them inline exposes nothing.
        let mut script = match self.credential() {
            Some(RealCredential::ApiKey(_)) => {
                format!("export ANTHROPIC_API_KEY={PLACEHOLDER_API_KEY}\n")
            }
            Some(oauth) => match credentials_file(&oauth) {
                Some(content) => format!(
                    "mkdir -p ~/.claude && cat > ~/.claude/.credentials.json <<'EOF'\n{content}\nEOF\n"
                ),
                None => String::new(),
            },
            None => String::new(),
        };
        let args = match mode {
            StartMode::Interactive => String::new(),
            StartMode::Resume { session_id } => format!(" --resume {}", quote(session_id)),
            StartMode::Headless { prompt, session_id } => {
                format!(" -p --session-id {} -- {}", quote(session_id), quote(prompt))
            }
        };
        script.push_str(&format!("exec claude --dangerously-skip-permissions{args}"));
        script
    }
}

/// `~/.claude/.credentials.json` for an OAuth credential: placeholders, real expiry and scopes.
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

/// `text` as one shell word.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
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
        let script = Claude::new(Some("real-key")).startup_script(&StartMode::Interactive);
        assert!(script.starts_with(&format!("export ANTHROPIC_API_KEY={PLACEHOLDER_API_KEY}\n")));
        assert!(!script.contains("real-key"));
    }

    #[test]
    fn oauth_mode_writes_credentials_file_then_execs_claude() {
        let claude = Claude::new(None);
        claude.set_credential(oauth());
        let script = claude.startup_script(&StartMode::Interactive);
        assert!(script.starts_with("mkdir -p ~/.claude && cat > ~/.claude/.credentials.json <<'EOF'\n"));
        assert!(!script.contains("real-access"));
        assert!(script.ends_with("\nEOF\nexec claude --dangerously-skip-permissions"));
    }

    #[test]
    fn without_credential_only_execs_claude() {
        let script = Claude::new(None).startup_script(&StartMode::Interactive);
        assert_eq!(script, "exec claude --dangerously-skip-permissions");
    }

    #[test]
    fn modes_pick_claude_arguments() {
        let claude = Claude::new(None);
        let resume = claude.startup_script(&StartMode::Resume { session_id: "abc" });
        assert!(resume.ends_with("exec claude --dangerously-skip-permissions --resume 'abc'"));
        let headless = claude.startup_script(&StartMode::Headless { prompt: "fix it's bug", session_id: "abc" });
        assert!(headless.ends_with(r"-p --session-id 'abc' -- 'fix it'\''s bug'"));
    }

    #[test]
    fn get_makes_a_fresh_agent_each_time() {
        assert!(get("claude", Some("key")).unwrap().credential().is_some());
        assert!(get("claude", None).unwrap().credential().is_none());
        assert!(get("codex", None).is_none());
    }
}
