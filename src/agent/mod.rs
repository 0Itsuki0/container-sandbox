//! The agents a sandbox can run.

mod claude;

use std::sync::Arc;

use crate::egress::{Claude, ServiceAuth};

/// How the agent starts. Follows how its container is started.
pub enum StartMode<'a> {
    /// Container attached, no earlier session: the agent as normal.
    Interactive,
    /// Container attached: continue `session_id`, the detached run's conversation.
    Resume { session_id: &'a str },
    /// Container detached: work `prompt` headless as `session_id`, then exit.
    Headless { prompt: &'a str, session_id: &'a str },
}

/// An agent is its own service's auth, plus how it starts in the container.
pub trait AgentProvider: ServiceAuth {
    /// The image the agent's container runs.
    fn image(&self) -> &'static str;

    /// The container's shell script: put the agent in its credential's auth mode, then exec it in `mode`.
    fn startup_script(&self, mode: &StartMode) -> String;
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
