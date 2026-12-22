use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;

use anyhow::Result;
use bytes::Bytes;
use http::{Request, Response, Uri};
use http_body_util::{BodyExt, Full, combinators::BoxBody};

use super::Credential;

/// A request or response body passing through the proxy.
pub type Body = BoxBody<Bytes, hyper::Error>;

/// Boxed so `ServiceAuth` can be used as `&dyn`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A service whose credential the proxy injects. Holds its own credential in memory.
pub trait ServiceAuth: Send + Sync {
    /// The service's name, e.g. `"anthropic"`. Keys its credential in Keychain.
    fn service(&self) -> &'static str;

    /// The hosts to terminate TLS for (decided at CONNECT, before any request is visible). Its
    /// credential hosts: always reachable, whatever the sandbox's network policy.
    fn intercepted_hosts(&self) -> &'static [&'static str];

    /// The credential held in memory.
    fn credential(&self) -> Option<Credential>;

    /// Replace the credential held in memory, e.g. with the one Keychain kept from the last launch.
    fn set_credential(&self, cred: Credential);

    /// Rewrite an outbound request: placeholder → real. The URI is absolute (`https://host/path`).
    fn on_request<'a>(&'a self, req: Request<Body>) -> BoxFuture<'a, Result<Request<Body>>>;

    /// Rewrite a response: real → placeholder. Returns the credential a login or refresh issued,
    /// already held in memory, so the caller can keep it for the next launch.
    fn on_response<'a>(
        &'a self,
        uri: &'a Uri,
        res: Response<Body>,
    ) -> BoxFuture<'a, Result<(Response<Body>, Option<Credential>)>>;
}


/// A body holding `bytes`.
pub(crate) fn full_body(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into())
        .map_err(|never: Infallible| match never {})
        .boxed()
}
