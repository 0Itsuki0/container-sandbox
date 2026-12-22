use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use http::header::{
    ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, TRANSFER_ENCODING,
};
use http::{HeaderValue, Request, Response, Uri};
use http_body_util::BodyExt;
use serde_json::{Value, json};

use super::{AgentProvider, Mount, Sharing, StartMode};
use crate::credential::{Body, BoxFuture, Credential, Secret, ServiceAuth, full_body};
use crate::shell::quote;

/// Claude's OAuth credentials, in its config dir.
const CREDENTIALS_FILE: &str = ".credentials.json";
/// In the sandbox's own config folder: the sandbox's own settings, layered by Claude over the host
/// agent config's `settings.json` (`--settings`).
const SANDBOX_SETTINGS_FILE: &str = "settings.sandbox.json";
/// In the sandbox's own config folder: the sandbox's own plugins, one per child (a folder or `.zip`),
/// loaded by Claude on top of the host's installed ones (`--plugin-dir`).
const SANDBOX_PLUGINS_DIR: &str = "plugins.sandbox";
/// Claude asks once whether to use a detected key, like on the host; the proxy sets the real one.
const PLACEHOLDER_API_KEY: &str = "sk-ant-api03-proxy-managed";
/// Shared read-only, from the host's `~/.claude`. Read-only because the host's Claude loads them too,
/// outside the sandbox: plugins and skills can carry hooks (shell commands), and `CLAUDE.md`, rules,
/// agents, commands, skills and output styles are instructions. Writable, a prompt-injected agent could run code on
/// the Mac, or steer the host's Claude.
/// Not `~/.claude.json`, `history.jsonl`, `ide/`, …: host state, secrets, macOS binaries.
/// Linked whole (`Sharing::ReadOnly`): files, and `plugins`, whose files refer to each other
/// (`installed_plugins.json`).
const READ_ONLY_WHOLE: [&str; 3] = ["CLAUDE.md", "settings.json", "plugins"];
/// Linked per file (`Sharing::ReadOnlyPerFile`): folders whose files (or, in `skills`, folders) stand
/// alone, so the sandbox can add its own beside them.
const READ_ONLY_PER_FILE: [&str; 5] = ["rules", "agents", "commands", "skills", "output-styles"];
/// Shared read-write, from the host's `~/.claude`: under it, only the workspace's own folder
/// (`project_dir_name`), its sessions.
const PROJECTS_DIR: &str = "projects";
const API_HOSTS: [&str; 2] = ["api.anthropic.com", "mcp-proxy.anthropic.com"];
const TOKEN_HOST: &str = "platform.claude.com";
const INTERCEPTED_HOSTS: [&str; 3] = [API_HOSTS[0], API_HOSTS[1], TOKEN_HOST];
const TOKEN_PATH: &str = "/v1/oauth/token";
const PLACEHOLDER_ACCESS_TOKEN: &str = "sk-ant-oat01-proxy-managed";
const PLACEHOLDER_REFRESH_TOKEN: &str = "sk-ant-ort01-proxy-managed";

/// Claude Code, authenticated by API key or claude.ai OAuth.
pub(crate) struct Claude {
    cred: RwLock<Option<Credential>>,
    /// Set by `new_session_id`: this run starts that session, rather than resuming one.
    new_session: AtomicBool,
}

impl Claude {
    /// With `api_key`, key mode; without, OAuth (loaded from Keychain or issued by `/login`).
    pub(crate) fn new(api_key: Option<&str>) -> Self {
        let cred = api_key.map(|key| Credential::ApiKey(Secret(key.to_owned())));
        Self { cred: RwLock::new(cred), new_session: AtomicBool::new(false) }
    }
}

impl AgentProvider for Claude {
    fn image(&self) -> &'static str {
        "docker.io/sbx/claude:latest"
    }

    /// A uuid: Claude takes the id of a new session from `--session-id`.
    fn new_session_id(&self) -> String {
        self.new_session.store(true, Ordering::Relaxed);
        uuid::Uuid::new_v4().to_string()
    }

    fn startup_script(&self, mode: &StartMode, session_id: &str, sandbox_settings: Option<&Value>) -> Result<String> {
        let config_dir = self.config_dir_in_container();
        let mut script = String::new();
        // Placeholders only, so writing them inline exposes nothing.
        match self.credential() {
            Some(Credential::ApiKey(_)) => {
                script.push_str(&format!("export ANTHROPIC_API_KEY={PLACEHOLDER_API_KEY}\n"));
            }
            Some(oauth) => {
                if let Some(content) = credentials_file(&oauth) {
                    script.push_str(&format!(
                        "mkdir -p \"{config_dir}\" && cat > \"{config_dir}/{CREDENTIALS_FILE}\" <<'EOF'\n{content}\nEOF\n"
                    ));
                }
            }
            None => {}
        }
        // One `--settings`, layered by Claude over the host agent config's `settings.json`: Claude
        // reads only the last one given, so the sandbox's own settings and the prompt hook go together.
        let mut settings = sandbox_settings.cloned().unwrap_or_else(|| json!({}));
        let Some(fields) = settings.as_object_mut() else {
            bail!("{SANDBOX_SETTINGS_FILE} must hold a JSON object");
        };
        // Attached only: files dropped into the terminal, fetched from the Mac before the prompt runs.
        if let StartMode::Interactive = mode {
            let command = r#""$CONTAINER_SANDBOX_FILE_REQUEST_HOOK""#;
            let hook = json!({"hooks": [{"type": "command", "command": command, "timeout": 130}]});
            fields
                .entry("hooks")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .with_context(|| format!("{SANDBOX_SETTINGS_FILE}: `hooks` must be an object"))?
                .entry("UserPromptSubmit")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .with_context(|| format!("{SANDBOX_SETTINGS_FILE}: `hooks.UserPromptSubmit` must be an array"))?
                .push(hook);
        }
        let settings = if fields.is_empty() { String::new() } else { format!(" --settings {}", quote(&settings.to_string())) };
        let session = if self.new_session.load(Ordering::Relaxed) { "--session-id" } else { "--resume" };
        let args = match mode {
            StartMode::Interactive => format!(" {session} {}{settings}", quote(session_id)),
            StartMode::Detached { prompt } => {
                format!(" -p {session} {}{settings} -- {}", quote(session_id), quote(prompt))
            }
        };
        // The sandbox's own plugins, if it has the folder; checked here, in the container, where the
        // config dir resolves. Before the session's arguments: a detached run's prompt ends the line.
        let plugins = format!("\"{config_dir}/{SANDBOX_PLUGINS_DIR}\"");
        script.push_str(&format!("if [ -d {plugins} ]; then set -- --plugin-dir {plugins}; fi\n"));
        script.push_str(&format!("exec claude --dangerously-skip-permissions \"$@\"{args}"));
        Ok(script)
    }

    fn sandbox_settings_file(&self) -> Option<&'static str> {
        Some(SANDBOX_SETTINGS_FILE)
    }

    /// As Claude resolves it. Left to the image: its own `~/.claude.json` sits next to it (with
    /// `CLAUDE_CONFIG_DIR` set elsewhere, Claude looks for `.claude.json` there instead).
    fn config_dir_in_container(&self) -> &'static str {
        "${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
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
    fn host_agent_config_mounts(&self, config_home: &Path, workspace: &Path) -> Vec<Mount> {
        let shared = READ_ONLY_WHOLE
            .iter()
            .map(|name| (name, Sharing::ReadOnly))
            .chain(READ_ONLY_PER_FILE.iter().map(|name| (name, Sharing::ReadOnlyPerFile)));
        let mut mounts: Vec<Mount> = shared
            .map(|(name, sharing)| Mount {
                host: config_home.join(name),
                in_config_dir: PathBuf::from(name),
                sharing,
            })
            .collect();
        // Same folder name on both sides (the workspace has the same path):
        // a session started in the sandbox resumes on the host, and the other way round.
        let project = Path::new(PROJECTS_DIR).join(project_dir_name(workspace));
        mounts.push(Mount {
            host: config_home.join(&project),
            in_config_dir: project,
            sharing: Sharing::ReadWrite,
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

/// `CREDENTIALS_FILE` (in the config dir) for an OAuth credential: placeholders, real expiry and scopes.
fn credentials_file(cred: &Credential) -> Option<String> {
    let Credential::OAuth { expires_at, scopes, .. } = cred else {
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

fn is_api_host(uri: &Uri) -> bool {
    uri.host().is_some_and(|host| API_HOSTS.contains(&host))
}

fn is_token_endpoint(uri: &Uri) -> bool {
    uri.host() == Some(TOKEN_HOST) && uri.path() == TOKEN_PATH
}

/// Replace `json[key]` with `placeholder`, returning the real value.
fn swap_in_placeholder(json: &mut Value, key: &str, placeholder: &str) -> Option<String> {
    let slot = json.get_mut(key)?;
    let real = slot.as_str()?.to_owned();
    *slot = Value::from(placeholder);
    Some(real)
}

async fn on_request(
    mut req: Request<Body>,
    cred: Option<&Credential>,
) -> Result<Request<Body>> {
    if is_api_host(req.uri()) {
        let placeholder = format!("Bearer {PLACEHOLDER_ACCESS_TOKEN}");
        let has_placeholder = req
            .headers()
            .get(AUTHORIZATION)
            .is_some_and(|value| value == placeholder.as_str());
        match cred {
            Some(Credential::ApiKey(key)) => {
                let headers = req.headers_mut();
                headers.insert("x-api-key", HeaderValue::from_str(&key.0)?);
                // A placeholder bearer must never reach Anthropic.
                if has_placeholder {
                    headers.remove(AUTHORIZATION);
                }
            }
            Some(Credential::OAuth { access_token, .. }) if has_placeholder => {
                let real = HeaderValue::from_str(&format!("Bearer {}", access_token.0))?;
                req.headers_mut().insert(AUTHORIZATION, real);
            }
            _ => {}
        }
        return Ok(req);
    }

    if is_token_endpoint(req.uri()) {
        // Keeps the response readable for `on_response`.
        req.headers_mut()
            .insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        if let Some(Credential::OAuth { refresh_token, .. }) = cred {
            let (mut parts, body) = req.into_parts();
            let body = body.collect().await?.to_bytes();
            let body = std::str::from_utf8(&body)?
                .replace(PLACEHOLDER_REFRESH_TOKEN, &refresh_token.0);
            parts.headers.remove(TRANSFER_ENCODING);
            parts.headers.insert(CONTENT_LENGTH, body.len().into());
            return Ok(Request::from_parts(parts, full_body(body)));
        }
    }
    Ok(req)
}

async fn on_response(
    uri: &Uri,
    res: Response<Body>,
    cred: Option<&Credential>,
) -> Result<(Response<Body>, Option<Credential>)> {
    if !is_token_endpoint(uri) || !res.status().is_success() {
        return Ok((res, None));
    }
    let (mut parts, body) = res.into_parts();
    ensure!(
        !parts.headers.contains_key(CONTENT_ENCODING),
        "token response is encoded; refusing to forward it unread"
    );
    let mut json: Value = serde_json::from_slice(&body.collect().await?.to_bytes())?;

    let access_token = swap_in_placeholder(&mut json, "access_token", PLACEHOLDER_ACCESS_TOKEN)
        .context("token response has no access_token")?;
    let previous = match cred {
        Some(Credential::OAuth { refresh_token, scopes, .. }) => Some((refresh_token, scopes)),
        _ => None,
    };
    // A refresh may omit refresh_token or scope; the previous ones stay valid.
    let refresh_token = match swap_in_placeholder(&mut json, "refresh_token", PLACEHOLDER_REFRESH_TOKEN) {
        Some(token) => token,
        None => previous
            .map(|(token, _)| token.0.clone())
            .context("token response has no refresh_token")?,
    };
    let scopes = match json["scope"].as_str() {
        Some(scope) => scope.split(' ').map(String::from).collect(),
        None => previous.map(|(_, scopes)| scopes.clone()).unwrap_or_default(),
    };
    let expires_in = json["expires_in"]
        .as_u64()
        .context("token response has no expires_in")?;

    let body = serde_json::to_vec(&json)?;
    parts.headers.remove(TRANSFER_ENCODING);
    parts.headers.insert(CONTENT_LENGTH, body.len().into());
    let issued = Credential::OAuth {
        access_token: Secret(access_token),
        refresh_token: Secret(refresh_token),
        expires_at: SystemTime::now() + Duration::from_secs(expires_in),
        scopes,
    };
    Ok((Response::from_parts(parts, full_body(body)), Some(issued)))
}

impl ServiceAuth for Claude {
    fn service(&self) -> &'static str {
        "anthropic"
    }

    fn intercepted_hosts(&self) -> &'static [&'static str] {
        &INTERCEPTED_HOSTS
    }

    fn credential(&self) -> Option<Credential> {
        self.cred.read().unwrap().clone()
    }

    fn set_credential(&self, cred: Credential) {
        *self.cred.write().unwrap() = Some(cred);
    }

    fn on_request<'a>(&'a self, req: Request<Body>) -> BoxFuture<'a, Result<Request<Body>>> {
        Box::pin(async move { on_request(req, self.credential().as_ref()).await })
    }

    fn on_response<'a>(
        &'a self,
        uri: &'a Uri,
        res: Response<Body>,
    ) -> BoxFuture<'a, Result<(Response<Body>, Option<Credential>)>> {
        Box::pin(async move {
            let (res, issued) = on_response(uri, res, self.credential().as_ref()).await?;
            if let Some(issued) = &issued {
                self.set_credential(issued.clone());
            }
            Ok((res, issued))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::get;

    fn oauth() -> Credential {
        Credential::OAuth {
            access_token: Secret("real-access".into()),
            refresh_token: Secret("real-refresh".into()),
            expires_at: UNIX_EPOCH + Duration::from_secs(1_000),
            scopes: vec!["user:inference".into()],
        }
    }

    /// `claude` after `new_session_id`, as `prepare_run` leaves it for a new session.
    fn new_session(claude: Claude) -> Claude {
        claude.new_session_id();
        claude
    }

    fn claude(cred: Option<Credential>) -> Claude {
        let claude = Claude::new(None);
        if let Some(cred) = cred {
            claude.set_credential(cred);
        }
        claude
    }

    fn request(uri: &str, auth: Option<&str>, body: &str) -> Request<Body> {
        let mut req = Request::post(uri);
        if let Some(auth) = auth {
            req = req.header(AUTHORIZATION, auth);
        }
        req.body(full_body(body.to_owned())).unwrap()
    }

    async fn text(body: Body) -> String {
        String::from_utf8(body.collect().await.unwrap().to_bytes().to_vec()).unwrap()
    }

    #[test]
    fn intercepts_only_anthropic_hosts() {
        let claude = Claude::new(None);
        assert_eq!(claude.intercepted_hosts(), ["api.anthropic.com", "mcp-proxy.anthropic.com", "platform.claude.com"]);
    }

    #[tokio::test]
    async fn swaps_placeholder_bearer_for_real_access_token() -> Result<()> {
        let req = request(
            "https://api.anthropic.com/v1/messages",
            Some("Bearer sk-ant-oat01-proxy-managed"),
            "",
        );
        let req = claude(Some(oauth())).on_request(req).await?;
        assert_eq!(req.headers()[AUTHORIZATION], "Bearer real-access");
        Ok(())
    }

    #[tokio::test]
    async fn leaves_non_placeholder_bearer_untouched() -> Result<()> {
        let req = request("https://api.anthropic.com/v1/messages", Some("Bearer other"), "");
        let req = claude(Some(oauth())).on_request(req).await?;
        assert_eq!(req.headers()[AUTHORIZATION], "Bearer other");
        Ok(())
    }

    #[tokio::test]
    async fn sets_api_key() -> Result<()> {
        let req = request("https://api.anthropic.com/v1/messages", None, "");
        let key = Credential::ApiKey(Secret("real-key".into()));
        let req = claude(Some(key)).on_request(req).await?;
        assert_eq!(req.headers()["x-api-key"], "real-key");
        Ok(())
    }

    #[tokio::test]
    async fn swaps_placeholder_refresh_token_in_body() -> Result<()> {
        let body = r#"{"grant_type":"refresh_token","refresh_token":"sk-ant-ort01-proxy-managed"}"#;
        let req = request("https://platform.claude.com/v1/oauth/token", None, body);
        let req = claude(Some(oauth())).on_request(req).await?;
        assert_eq!(req.headers()[ACCEPT_ENCODING], "identity");
        assert_eq!(
            text(req.into_body()).await,
            r#"{"grant_type":"refresh_token","refresh_token":"real-refresh"}"#
        );
        Ok(())
    }

    #[tokio::test]
    async fn replaces_issued_tokens_with_placeholders() -> Result<()> {
        let uri: Uri = "https://platform.claude.com/v1/oauth/token".parse()?;
        let body = r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600,"scope":"user:inference user:profile"}"#;
        let res = Response::new(full_body(body));
        let claude = claude(None);
        let (res, issued) = claude.on_response(&uri, res).await?;
        assert_eq!(claude.credential(), issued, "the issued credential is held in memory");

        let json: Value = serde_json::from_str(&text(res.into_body()).await)?;
        assert_eq!(json["access_token"], PLACEHOLDER_ACCESS_TOKEN);
        assert_eq!(json["refresh_token"], PLACEHOLDER_REFRESH_TOKEN);
        assert_eq!(json["expires_in"], 3600);

        let Some(Credential::OAuth { access_token, refresh_token, scopes, .. }) = issued else {
            panic!("expected an OAuth credential");
        };
        assert_eq!(access_token.0, "new-access");
        assert_eq!(refresh_token.0, "new-refresh");
        assert_eq!(scopes, ["user:inference", "user:profile"]);
        Ok(())
    }

    #[tokio::test]
    async fn keeps_previous_refresh_token_when_response_omits_it() -> Result<()> {
        let uri: Uri = "https://platform.claude.com/v1/oauth/token".parse()?;
        let res = Response::new(full_body(r#"{"access_token":"new-access","expires_in":3600}"#));
        let (_, issued) = claude(Some(oauth())).on_response(&uri, res).await?;
        let Some(Credential::OAuth { refresh_token, scopes, .. }) = issued else {
            panic!("expected an OAuth credential");
        };
        assert_eq!(refresh_token.0, "real-refresh");
        assert_eq!(scopes, ["user:inference"]);
        Ok(())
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
        let script = new_session(Claude::new(Some("real-key"))).startup_script(&StartMode::Interactive, "s", None).unwrap();
        assert!(script.starts_with(&format!(
            "export ANTHROPIC_API_KEY={PLACEHOLDER_API_KEY}\n"
        )));
        assert!(!script.contains("real-key"));
    }

    #[test]
    fn oauth_mode_writes_credentials_file_then_execs_claude() {
        let claude = new_session(Claude::new(None));
        claude.set_credential(oauth());
        let script = claude.startup_script(&StartMode::Interactive, "s", None).unwrap();
        let config_dir = claude.config_dir_in_container();
        assert!(script.starts_with(&format!(
            "mkdir -p \"{config_dir}\" && cat > \"{config_dir}/{CREDENTIALS_FILE}\" <<'EOF'\n"
        )));
        assert!(!script.contains("real-access"));
        assert!(script.contains("\nexec claude --dangerously-skip-permissions \"$@\" --session-id 's' --settings "));
    }

    #[test]
    fn without_credential_only_execs_claude() {
        let claude = new_session(Claude::new(None));
        let script = claude.startup_script(&StartMode::Interactive, "s", None).unwrap();
        let plugins = format!("\"{}/{SANDBOX_PLUGINS_DIR}\"", claude.config_dir_in_container());
        assert!(script.starts_with(&format!(
            "if [ -d {plugins} ]; then set -- --plugin-dir {plugins}; fi\nexec claude --dangerously-skip-permissions \"$@\" --session-id 's' --settings "
        )));
    }

    #[test]
    fn the_sandboxs_own_plugins_are_passed_only_if_it_has_the_folder() {
        let config = tempfile::tempdir().unwrap();
        let script = Claude::new(None).startup_script(&StartMode::Detached { prompt: "task" }, "s", None).unwrap();
        // The script up to `exec`, then print the arguments Claude would get.
        let probe = script.replace("exec claude --dangerously-skip-permissions", "printf '%s\\n'");
        let run = |probe: &str| {
            let output = std::process::Command::new("sh")
                .args(["-c", probe])
                .env("CLAUDE_CONFIG_DIR", config.path())
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        assert!(!run(&probe).contains("--plugin-dir"), "no folder: no --plugin-dir");
        std::fs::create_dir(config.path().join(SANDBOX_PLUGINS_DIR)).unwrap();
        let arguments = run(&probe);
        let expected = format!("--plugin-dir\n{}/{SANDBOX_PLUGINS_DIR}\n-p\n", config.path().display());
        assert!(arguments.starts_with(&expected), "the folder, before the detached run's arguments: {arguments}");
        assert!(arguments.ends_with("--\ntask\n"));
    }

    #[test]
    fn mode_and_session_pick_claude_arguments() {
        let resuming = Claude::new(None);
        let interactive = resuming.startup_script(&StartMode::Interactive, "abc", None).unwrap();
        assert!(interactive.contains("exec claude --dangerously-skip-permissions \"$@\" --resume 'abc' --settings "));
        let detached = resuming.startup_script(&StartMode::Detached { prompt: "fix it's bug" }, "abc", None).unwrap();
        assert!(detached.ends_with(r"-p --resume 'abc' -- 'fix it'\''s bug'"));
        assert!(!detached.contains("--settings"), "no prompt hook for detached runs");
        let new = new_session(Claude::new(None));
        let detached = new.startup_script(&StartMode::Detached { prompt: "task" }, "abc", None).unwrap();
        assert!(detached.ends_with("-p --session-id 'abc' -- 'task'"));
    }

    #[test]
    fn attached_modes_register_the_prompt_hook() {
        let script = new_session(Claude::new(None)).startup_script(&StartMode::Interactive, "s", None).unwrap();
        let output = std::process::Command::new("sh")
            .args(["-c", &format!("printf %s {}", script.split(" --settings ").nth(1).unwrap())])
            .output()
            .unwrap();
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        let command = json["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(command, r#""$CONTAINER_SANDBOX_FILE_REQUEST_HOOK""#);
    }

    /// The `--settings` JSON `script` passes Claude, as the shell would pass it.
    fn settings_passed(script: &str) -> Value {
        let quoted = script.split(" --settings ").nth(1).unwrap().split(" -- ").next().unwrap();
        let output = std::process::Command::new("sh").args(["-c", &format!("printf %s {quoted}")]).output().unwrap();
        serde_json::from_slice(&output.stdout).unwrap()
    }

    #[test]
    fn sandbox_settings_are_passed_with_the_prompt_hook() {
        let own = json!({
            "permissions": {"allow": ["Bash(npm test)"]},
            "hooks": {"UserPromptSubmit": [{"hooks": [{"type": "command", "command": "own"}]}]}
        });
        let attached = settings_passed(&Claude::new(None).startup_script(&StartMode::Interactive, "s", Some(&own)).unwrap());
        assert_eq!(attached["permissions"], own["permissions"]);
        let prompt_hooks = attached["hooks"]["UserPromptSubmit"].as_array().unwrap();
        assert_eq!(prompt_hooks[0], own["hooks"]["UserPromptSubmit"][0], "the sandbox's own hook kept");
        assert_eq!(prompt_hooks[1]["hooks"][0]["command"], r#""$CONTAINER_SANDBOX_FILE_REQUEST_HOOK""#);
        let detached = Claude::new(None).startup_script(&StartMode::Detached { prompt: "task" }, "s", Some(&own)).unwrap();
        assert_eq!(settings_passed(&detached), own, "detached: the sandbox's own, no prompt hook");
        assert!(detached.ends_with(" -- 'task'"));
    }

    #[test]
    fn sandbox_settings_that_are_not_an_object_are_refused() {
        let claude = Claude::new(None);
        assert!(claude.startup_script(&StartMode::Interactive, "s", Some(&json!([1]))).is_err());
        assert!(claude.startup_script(&StartMode::Interactive, "s", Some(&json!({"hooks": []}))).is_err());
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
    fn host_agent_config_mounts_share_settings_read_only_and_the_project_read_write() -> Result<()> {
        let host = Path::new("/Users/me/.claude");
        let mounts = Claude::new(None).host_agent_config_mounts(host, Path::new("/Users/me/app"));
        let sharing = |name: &str| mounts.iter().find(|m| m.in_config_dir == Path::new(name)).unwrap().sharing;
        assert_eq!(sharing("settings.json"), Sharing::ReadOnly);
        assert_eq!(sharing("plugins"), Sharing::ReadOnly);
        assert_eq!(sharing("skills"), Sharing::ReadOnlyPerFile);
        assert_eq!(mounts.iter().filter(|m| m.sharing != Sharing::ReadWrite).count(), 8);
        let project = mounts.iter().find(|m| m.sharing == Sharing::ReadWrite).unwrap();
        assert_eq!(project.host, host.join("projects/-Users-me-app"));
        assert_eq!(project.in_config_dir, Path::new("projects/-Users-me-app"));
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
