//! Egress proxy: passes all traffic through, intercepts only the hosts a `ServiceAuth` claims.

mod ca;
mod keychain;
mod proxy;
mod service_auth;

pub(crate) use proxy::{Egress, Subnet};

/// The proxy, on every sandbox network's gateway.
pub(crate) const PROXY_PORT: u16 = 3128;
pub use service_auth::{Body, BoxFuture, RealCredential, Secret, ServiceAuth};
pub(crate) use service_auth::full_body;
