//! Sandboxes: each one a container, its own internal network, its folders, a registry entry.
//! A sandbox owns them; its container is recreated when gone.
//!
//! - `sandbox_process`: `run`, `ls`, `stop`, `rm`, `prune`, as the CLI runs them
//! - `setup`: creating a sandbox, recreating its container, its settings and scripts for a run
//! - `registry`: `sandboxes.json`
//! - `lock`: one operation at a time per sandbox
//! - `container`: Apple's `container` CLI
//! - `mirror`: the read-only settings mirror

pub mod sandbox_process;
pub(crate) mod container;
mod lock;
mod mirror;
pub(crate) mod registry;
pub(crate) mod setup;
