use std::sync::RwLock;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use http::header::{
    ACCEPT_ENCODING, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, TRANSFER_ENCODING,
};
use http::{HeaderValue, Request, Response, Uri};
use http_body_util::BodyExt;
use serde_json::Value;

use super::service_auth::{Body, BoxFuture, RealCredential, Secret, ServiceAuth, full_body};

const API_HOSTS: [&str; 2] = ["api.anthropic.com", "mcp-proxy.anthropic.com"];
const TOKEN_HOST: &str = "platform.claude.com";
const TOKEN_PATH: &str = "/v1/oauth/token";
pub(crate) const PLACEHOLDER_ACCESS_TOKEN: &str = "sk-ant-oat01-proxy-managed";
pub(crate) const PLACEHOLDER_REFRESH_TOKEN: &str = "sk-ant-ort01-proxy-managed";

/// Claude Code, authenticated by API key or claude.ai OAuth.
pub(crate) struct Claude {
    cred: RwLock<Option<RealCredential>>,
}

impl Claude {
    /// With `api_key`, key mode; without, OAuth (loaded from Keychain or issued by `/login`).
    pub(crate) fn new(api_key: Option<&str>) -> Self {
        let cred = api_key.map(|key| RealCredential::ApiKey(Secret(key.to_owned())));
        Self { cred: RwLock::new(cred) }
    }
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
    cred: Option<&RealCredential>,
) -> Result<Request<Body>> {
    if is_api_host(req.uri()) {
        let placeholder = format!("Bearer {PLACEHOLDER_ACCESS_TOKEN}");
        let has_placeholder = req
            .headers()
            .get(AUTHORIZATION)
            .is_some_and(|value| value == placeholder.as_str());
        match cred {
            Some(RealCredential::ApiKey(key)) => {
                let headers = req.headers_mut();
                headers.insert("x-api-key", HeaderValue::from_str(&key.0)?);
                // A placeholder bearer must never reach Anthropic.
                if has_placeholder {
                    headers.remove(AUTHORIZATION);
                }
            }
            Some(RealCredential::OAuth { access_token, .. }) if has_placeholder => {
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
        if let Some(RealCredential::OAuth { refresh_token, .. }) = cred {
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
    cred: Option<&RealCredential>,
) -> Result<(Response<Body>, Option<RealCredential>)> {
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
        Some(RealCredential::OAuth { refresh_token, scopes, .. }) => Some((refresh_token, scopes)),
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
    let issued = RealCredential::OAuth {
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

    fn intercepts(&self, host: &str) -> bool {
        host == TOKEN_HOST || API_HOSTS.contains(&host)
    }

    fn credential(&self) -> Option<RealCredential> {
        self.cred.read().unwrap().clone()
    }

    fn set_credential(&self, cred: RealCredential) {
        *self.cred.write().unwrap() = Some(cred);
    }

    fn on_request<'a>(&'a self, req: Request<Body>) -> BoxFuture<'a, Result<Request<Body>>> {
        Box::pin(async move { on_request(req, self.credential().as_ref()).await })
    }

    fn on_response<'a>(
        &'a self,
        uri: &'a Uri,
        res: Response<Body>,
    ) -> BoxFuture<'a, Result<(Response<Body>, Option<RealCredential>)>> {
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
    use std::time::UNIX_EPOCH;

    use super::*;

    fn oauth() -> RealCredential {
        RealCredential::OAuth {
            access_token: Secret("real-access".into()),
            refresh_token: Secret("real-refresh".into()),
            expires_at: UNIX_EPOCH + Duration::from_secs(1_000),
            scopes: vec!["user:inference".into()],
        }
    }

    fn claude(cred: Option<RealCredential>) -> Claude {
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
        assert!(claude.intercepts("api.anthropic.com"));
        assert!(claude.intercepts("mcp-proxy.anthropic.com"));
        assert!(claude.intercepts("platform.claude.com"));
        assert!(!claude.intercepts("github.com"));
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
        let key = RealCredential::ApiKey(Secret("real-key".into()));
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

        let Some(RealCredential::OAuth { access_token, refresh_token, scopes, .. }) = issued else {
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
        let Some(RealCredential::OAuth { refresh_token, scopes, .. }) = issued else {
            panic!("expected an OAuth credential");
        };
        assert_eq!(refresh_token.0, "real-refresh");
        assert_eq!(scopes, ["user:inference"]);
        Ok(())
    }

}
