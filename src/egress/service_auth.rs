use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::time::SystemTime;

use anyhow::Result;
use bytes::Bytes;
use http::{Request, Response, Uri};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use serde::{Deserialize, Serialize};

/// A request or response body passing through the proxy.
pub type Body = BoxBody<Bytes, hyper::Error>;

pub trait ServiceAuth: Send + Sync + 'static {
    /// Whether to terminate TLS for `host`. Decided at CONNECT, before any request is visible.
    fn intercepts(&self, host: &str) -> bool;

    /// Rewrite an outbound request: placeholder → real. The URI is absolute (`https://host/path`).
    fn on_request(
        &self,
        req: Request<Body>,
        cred: Option<&RealCredential>,
    ) -> impl Future<Output = Result<Request<Body>>> + Send;

    /// Rewrite a response: real → placeholder. Returns the credential a login or refresh issued.
    fn on_response(
        &self,
        uri: &Uri,
        res: Response<Body>,
        cred: Option<&RealCredential>,
    ) -> impl Future<Output = Result<(Response<Body>, Option<RealCredential>)>> + Send;

    /// The placeholder credentials file to pre-write in the container: path under home, content.
    fn credential_file(&self, cred: &RealCredential) -> Option<(&'static str, String)>;
}

/// The real secret, held on the host. The container only ever sees placeholders.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RealCredential {
    ApiKey(Secret),
    OAuth {
        access_token: Secret,
        refresh_token: Secret,
        expires_at: SystemTime,
        scopes: Vec<String>,
    },
}

/// A secret string. `Debug` never prints it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Secret(pub String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// A body holding `bytes`.
pub(crate) fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into())
        .map_err(|never: Infallible| match never {})
        .boxed()
}
