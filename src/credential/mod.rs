//! Credentials: a service's, per sandbox. The proxy holds the real ones and injects them; the
//! container only ever sees placeholders. Kept in the Keychain between launches.
//!
//! - `service_auth`: a service whose credential the proxy injects (`ServiceAuth`)
//! - `keychain`: each sandbox's credentials in the macOS Keychain

pub(crate) mod keychain;
mod service_auth;

use std::fmt;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

pub use service_auth::{Body, BoxFuture, ServiceAuth};
pub(crate) use service_auth::full_body;

/// A service's credential. Held on the host: the container only ever sees placeholders.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Credential {
    ApiKey(Secret),
    OAuth {
        access_token: Secret,
        refresh_token: Secret,
        expires_at: SystemTime,
        scopes: Vec<String>,
    },
}

/// A secret string. `Debug` never prints it.
/// No plain `String`: `Credential` derives `Debug`, so with plain strings any `{:?}` of one (an
/// error message, an `eprintln!` into `daemon.log`, a failing test) would print the real token.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Secret(pub(crate) String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}
