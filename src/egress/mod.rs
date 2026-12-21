//! Egress proxy: passes the traffic each sandbox's network policy allows, intercepts only the hosts a
//! `ServiceAuth` claims.

mod ca;
mod keychain;
mod network_policy;
mod proxy;
mod service_auth;

pub use network_policy::{NetworkAction, NetworkPolicy};
pub(crate) use proxy::{Egress, Subnet};

/// The proxy, on every sandbox network's gateway.
pub(crate) const PROXY_PORT: u16 = 3128;
pub use service_auth::{Body, BoxFuture, Credential, Secret, ServiceAuth};
pub(crate) use service_auth::full_body;
