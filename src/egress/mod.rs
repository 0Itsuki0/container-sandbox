//! Egress proxy: passes all traffic through, intercepts only the hosts a `ServiceAuth` claims.

mod ca;
mod claude;
mod keychain;
mod proxy;
mod service_auth;

pub(crate) use claude::{Claude, PLACEHOLDER_ACCESS_TOKEN, PLACEHOLDER_REFRESH_TOKEN};
pub(crate) use proxy::{Egress, Subnet};
pub use service_auth::{Body, BoxFuture, RealCredential, Secret, ServiceAuth};
