//! Egress proxy: passes all traffic through, intercepts only the hosts a `ServiceAuth` claims.

mod ca;
mod claude;
mod keychain;
mod proxy;
mod service_auth;

use std::net::SocketAddr;

use anyhow::Result;

pub use claude::Claude;
pub use proxy::Egress;
pub use service_auth::{Body, RealCredential, Secret, ServiceAuth};

/// The agent a sandbox runs, given by the caller.
#[derive(Clone, Copy, Debug)]
pub enum Agent {
    Claude,
}

impl Agent {
    /// Start the egress proxy for this agent. `sandbox_id` keys its credential in Keychain.
    pub fn start_egress(self, bind: SocketAddr, sandbox_id: &str) -> Result<Egress> {
        match self {
            Agent::Claude => Egress::start(Claude, bind, sandbox_id),
        }
    }
}
