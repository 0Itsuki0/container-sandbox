//! The agents a sandbox can run.

mod claude;

use std::sync::Arc;

use crate::egress::{Claude, ServiceAuth};

/// An agent is its own service's auth, plus how it starts in the container.
pub trait AgentProvider: ServiceAuth {
    /// The image the agent's container runs.
    fn image(&self) -> &'static str;

    /// The container's shell script: put the agent in its credential's auth mode, then exec it.
    fn startup_script(&self) -> String;
}

/// Each agent's name, and how to make it from an optional API key.
/// A constructor, not an instance: each run's agent holds its own credential.
pub static ALL: &[(&str, fn(Option<&str>) -> Arc<dyn AgentProvider>)] =
    &[("claude", |api_key| Arc::new(Claude::new(api_key)))];

pub fn get(agent: &str, api_key: Option<&str>) -> Option<Arc<dyn AgentProvider>> {
    ALL.iter()
        .find(|(name, _)| *name == agent)
        .map(|(_, new)| new(api_key))
}
