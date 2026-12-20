//! Egress proxy: passes all traffic through, intercepts only the hosts a `ServiceAuth` claims.

mod ca;
mod keychain;
mod proxy;
mod service_auth;

pub(crate) use proxy::{Egress, Subnet};
pub use service_auth::{Body, BoxFuture, RealCredential, Secret, ServiceAuth};
pub(crate) use service_auth::full_body;
