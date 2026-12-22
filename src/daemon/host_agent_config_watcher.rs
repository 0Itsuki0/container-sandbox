//! Keeping running sandboxes' host agent config in sync with the Mac. One watcher (FSEvents) on the config
//! homes they use triggers a sandbox's sync (`sandbox::setup::sync_host_agent_config_locked`), debounced; the
//! sync itself reads everything again. A sandbox is watched while its `HostAgentConfigWatch` lives: held by
//! its running entry, so it follows the running sandboxes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::sandbox::setup::{self, HostAgentConfigSources};

/// A sandbox is synced this long after its last event: an editor's save is several events.
const DEBOUNCE: Duration = Duration::from_millis(300);
/// A path removed and still missing when the debounce ends: rechecked this often, this long, before
/// it counts as removed. A replace can arrive as a remove, then an add, apart.
const REMOVED_RECHECK: Duration = Duration::from_millis(50);
const REMOVED_WAIT: Duration = Duration::from_secs(1);

/// The daemon's settings sync: sends to its thread.
pub(super) struct HostAgentConfigWatcher {
    messages: Sender<Message>,
}

/// Sandbox `name` watched until this is dropped.
pub(super) struct HostAgentConfigWatch {
    name: String,
    messages: Sender<Message>,
}

enum Message {
    /// One more watch of sandbox `name`: a new running entry can come before the old one is dropped.
    Watch(String),
    /// Sandbox `name`'s sources read again, if it's watched.
    RereadSources(String),
    Unwatch(String),
    Event(notify::Result<Event>),
}

impl HostAgentConfigWatcher {
    pub(super) fn start() -> Result<Self> {
        let (messages, received) = mpsc::channel();
        let events = messages.clone();
        let watcher = notify::recommended_watcher(move |event| {
            let _ = events.send(Message::Event(event));
        })?;
        thread::spawn(move || WatcherState::new(watcher).run(&received));
        Ok(Self { messages })
    }

    /// Watch sandbox `name`, synced now, until the returned watch is dropped.
    pub(super) fn watch(&self, name: &str) -> HostAgentConfigWatch {
        let _ = self.messages.send(Message::Watch(name.to_owned()));
        HostAgentConfigWatch { name: name.to_owned(), messages: self.messages.clone() }
    }

    /// Sandbox `name`'s sources read again, if it's watched: its config home may have switched.
    pub(super) fn reread_sources(&self, name: &str) {
        let _ = self.messages.send(Message::RereadSources(name.to_owned()));
    }
}

impl Drop for HostAgentConfigWatch {
    fn drop(&mut self) {
        let _ = self.messages.send(Message::Unwatch(std::mem::take(&mut self.name)));
    }
}

/// A sandbox's sync waiting to run.
struct PendingSync {
    due: Instant,
    /// Paths removed or renamed away since its last sync.
    removed: Vec<PathBuf>,
    /// When its sync was first held for a removed path still missing.
    held_since: Option<Instant>,
}

/// The thread's state: what's watched, and the syncs waiting to run.
struct WatcherState {
    watcher: RecommendedWatcher,
    /// Each watched sandbox's watches (`HostAgentConfigWatch`es alive).
    watches_per_sandbox: HashMap<String, usize>,
    sources: HashMap<String, HostAgentConfigSources>,
    /// Each watched path (a home, a symlink's target outside it), and how many sandboxes need it.
    sandboxes_per_path: HashMap<PathBuf, usize>,
    pending: HashMap<String, PendingSync>,
}

impl WatcherState {
    fn new(watcher: RecommendedWatcher) -> Self {
        Self { watcher, watches_per_sandbox: HashMap::new(), sources: HashMap::new(), sandboxes_per_path: HashMap::new(), pending: HashMap::new() }
    }

    fn run(mut self, received: &mpsc::Receiver<Message>) {
        loop {
            let wait = self.pending.values().map(|pending| pending.due).min().map(|due| due.saturating_duration_since(Instant::now()));
            let message = match wait {
                Some(wait) => received.recv_timeout(wait),
                None => received.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match message {
                Ok(Message::Watch(name)) => {
                    let watches = self.watches_per_sandbox.entry(name.clone()).or_insert(0);
                    *watches += 1;
                    if *watches == 1 {
                        self.read_sources(&name);
                        // Synced now: one already running when this daemon started may be behind.
                        self.schedule_sync(&name, Instant::now(), None);
                    }
                }
                Ok(Message::RereadSources(name)) => {
                    if self.watches_per_sandbox.contains_key(&name) {
                        self.read_sources(&name);
                    }
                }
                Ok(Message::Unwatch(name)) => {
                    let Some(watches) = self.watches_per_sandbox.get_mut(&name) else { continue };
                    *watches -= 1;
                    if *watches == 0 {
                        self.watches_per_sandbox.remove(&name);
                        self.pending.remove(&name);
                        if let Some(sources) = self.sources.remove(&name) {
                            self.unwatch_unneeded_paths(&sources);
                        }
                    }
                }
                Ok(Message::Event(Ok(event))) => self.on_event(&event),
                Ok(Message::Event(Err(error))) => eprintln!("settings watcher: {error}"),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.run_due_syncs();
        }
    }

    fn on_event(&mut self, event: &Event) {
        let due = Instant::now() + DEBOUNCE;
        // FSEvents fell behind: every sandbox synced in full, as the sync always is.
        if event.need_rescan() {
            let names: Vec<String> = self.sources.keys().cloned().collect();
            for name in names {
                self.schedule_sync(&name, due, None);
            }
            return;
        }
        let removed = event.kind.is_remove() || matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)));
        for path in &event.paths {
            let names: Vec<String> = self
                .sources
                .iter()
                .filter(|(_, sources)| triggers_sync(sources, path))
                .map(|(name, _)| name.clone())
                .collect();
            for name in names {
                self.schedule_sync(&name, due, removed.then(|| path.clone()));
            }
        }
    }

    /// Sandbox `name`'s sync, at `due`: each event moves it later (the debounce); `removed` remembered.
    fn schedule_sync(&mut self, name: &str, due: Instant, removed: Option<PathBuf>) {
        let pending = self.pending.entry(name.to_owned()).or_insert(PendingSync { due, removed: Vec::new(), held_since: None });
        pending.due = due;
        pending.removed.extend(removed);
    }

    /// Run the syncs that are due, holding one whose removed path is still missing, up to `REMOVED_WAIT`.
    fn run_due_syncs(&mut self) {
        let now = Instant::now();
        let due: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.due <= now)
            .map(|(name, _)| name.clone())
            .collect();
        for name in due {
            let Some(pending) = self.pending.get_mut(&name) else { continue };
            if pending.removed.iter().any(|path| !path.exists()) {
                let held_since = *pending.held_since.get_or_insert(now);
                if now.duration_since(held_since) < REMOVED_WAIT {
                    pending.due = now + REMOVED_RECHECK;
                    continue;
                }
            }
            self.pending.remove(&name);
            if let Err(error) = setup::sync_host_agent_config_locked(&name) {
                eprintln!("settings sync for {name} failed: {error:#}");
            }
            // A sync may find new symlinks.
            if self.watches_per_sandbox.contains_key(&name) {
                self.read_sources(&name);
            }
        }
    }

    /// Read sandbox `name`'s sources again and watch what they need, releasing what they no longer do.
    fn read_sources(&mut self, name: &str) {
        let sources = match setup::host_agent_config_sources(name) {
            Ok(Some(sources)) => sources,
            Ok(None) => return,
            Err(error) => return eprintln!("settings sources of {name}: {error:#}"),
        };
        for path in watched_paths(&sources) {
            let count = self.sandboxes_per_path.entry(path.clone()).or_insert(0);
            if *count == 0
                && let Err(error) = self.watcher.watch(&path, RecursiveMode::Recursive)
            {
                eprintln!("watching {}: {error}", path.display());
            }
            *count += 1;
        }
        if let Some(previous) = self.sources.insert(name.to_owned(), sources) {
            self.unwatch_unneeded_paths(&previous);
        }
    }

    /// Stop watching what only `sources` needed.
    fn unwatch_unneeded_paths(&mut self, sources: &HostAgentConfigSources) {
        for path in watched_paths(sources) {
            let Some(count) = self.sandboxes_per_path.get_mut(&path) else { continue };
            *count -= 1;
            if *count == 0 {
                self.sandboxes_per_path.remove(&path);
                let _ = self.watcher.unwatch(&path);
            }
        }
    }
}

/// The folders watched for `sources`: the home (its shared entries may not exist yet, and a path
/// that doesn't can't be watched), and the symlink targets outside it.
fn watched_paths(sources: &HostAgentConfigSources) -> Vec<PathBuf> {
    std::iter::once(sources.home.clone()).chain(sources.linked.iter().cloned()).collect()
}

/// Whether a change at `path` is one the sync reads: under a shared entry, or a symlink's target.
/// The rest of the home (`projects/`, `history.jsonl`, …) changes on nearly every agent turn.
fn triggers_sync(sources: &HostAgentConfigSources, path: &Path) -> bool {
    sources.shared.iter().chain(&sources.linked).any(|read| path.starts_with(read))
}
