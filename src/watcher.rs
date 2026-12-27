use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ::notify::event::ModifyKind;
use ::notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use redb::Database;

use crate::db;
use crate::paths::Context as AppContext;
use crate::providers;
use crate::store::{Change, SESSION_RETENTION, Store, now_ms};

const COALESCE: Duration = Duration::from_millis(100);
pub(crate) const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Default)]
pub struct WatchFallback {
    pub claude: AtomicBool,
    pub codex: AtomicBool,
    pub dsh: AtomicBool,
}

impl WatchFallback {
    pub fn all_enabled() -> Self {
        Self {
            claude: AtomicBool::new(true),
            codex: AtomicBool::new(true),
            dsh: AtomicBool::new(true),
        }
    }
}

enum WatchMsg {
    Event(::notify::Result<Event>),
    Stop,
}

pub struct WatcherHandle {
    tx: mpsc::Sender<WatchMsg>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(WatchMsg::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Dirty {
    pub claude: bool,
    pub codex: bool,
    pub dsh: bool,
}

impl Dirty {
    fn any(self) -> bool {
        self.claude || self.codex || self.dsh
    }

    fn merge(&mut self, other: Self) {
        self.claude |= other.claude;
        self.codex |= other.codex;
        self.dsh |= other.dsh;
    }
}

struct WatchTargets {
    claude_root: PathPair,
    claude_sessions: PathPair,
    claude_desktop_dirs: Vec<PathPair>,
    codex_root: PathPair,
    codex_index: PathPair,
    codex_archived: PathPair,
    codex_sessions: PathPair,
    dsh_root: PathPair,
    dsh_storages: PathPair,
    dsh_workspace: PathPair,
    watched: HashSet<PathBuf>,
}

/// Stores both the raw path and its canonicalized form so macOS FSEvents paths
/// under `/private/var` still match tempdirs created under `/var`.
#[derive(Clone)]
struct PathPair {
    raw: PathBuf,
    canonical: PathBuf,
}

impl PathPair {
    fn new(path: PathBuf) -> Self {
        let canonical = canonicalize_best_effort(&path);
        Self {
            raw: path,
            canonical,
        }
    }

    fn refresh(&mut self) {
        self.canonical = canonicalize_best_effort(&self.raw);
    }

    fn equals(&self, candidate: &Path) -> bool {
        candidate == self.raw || candidate == self.canonical
    }

    fn contains(&self, candidate: &Path) -> bool {
        candidate.starts_with(&self.raw) || candidate.starts_with(&self.canonical)
    }
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut suffix = Vec::new();
    let mut cursor = path;
    while let Some(name) = cursor.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        if let Ok(mut canonical) = std::fs::canonicalize(parent) {
            for part in suffix.into_iter().rev() {
                canonical.push(part);
            }
            return canonical;
        }
        cursor = parent;
    }
    path.to_path_buf()
}

impl WatchTargets {
    fn new(ctx: &AppContext) -> Self {
        Self {
            claude_root: PathPair::new(ctx.claude_config_dir.clone()),
            claude_sessions: PathPair::new(ctx.claude_config_dir.join("sessions")),
            claude_desktop_dirs: providers::claude::desktop_session_dirs(ctx)
                .into_iter()
                .map(PathPair::new)
                .collect(),
            codex_root: PathPair::new(ctx.codex_home.clone()),
            codex_index: PathPair::new(ctx.codex_home.join("session_index.jsonl")),
            codex_archived: PathPair::new(ctx.codex_home.join("archived_sessions")),
            codex_sessions: PathPair::new(ctx.codex_home.join("sessions")),
            dsh_root: PathPair::new(ctx.dsh_home.clone()),
            dsh_storages: PathPair::new(ctx.dsh_home.join("storages")),
            dsh_workspace: PathPair::new(ctx.dsh_home.join("storages").join("workspace.json")),
            watched: HashSet::new(),
        }
    }

    fn watch_dir(
        &mut self,
        watcher: &mut RecommendedWatcher,
        path: &Path,
        mode: RecursiveMode,
    ) -> bool {
        if self.watched.contains(path) {
            return true;
        }
        if !path.is_dir() {
            return false;
        }
        match watcher.watch(path, mode) {
            Ok(()) => {
                self.watched.insert(path.to_path_buf());
                true
            }
            Err(_) => false,
        }
    }

    fn attach_initial(&mut self, watcher: &mut RecommendedWatcher, fallback: &WatchFallback) {
        let mut claude_ok = self.watch_dir(
            watcher,
            &self.claude_root.raw.clone(),
            RecursiveMode::NonRecursive,
        );
        let claude_sessions = self.claude_sessions.raw.clone();
        if claude_sessions.is_dir() {
            claude_ok &= self.watch_dir(watcher, &claude_sessions, RecursiveMode::NonRecursive);
        }
        let desktop_dirs: Vec<PathBuf> = self
            .claude_desktop_dirs
            .iter()
            .map(|pair| pair.raw.clone())
            .collect();
        for dir in desktop_dirs {
            if dir.is_dir() {
                claude_ok &= self.watch_dir(watcher, &dir, RecursiveMode::Recursive);
            } else if let Some(parent) = dir.parent()
                && parent.is_dir()
            {
                let _ = self.watch_dir(watcher, parent, RecursiveMode::NonRecursive);
            }
        }
        fallback.claude.store(!claude_ok, Ordering::Relaxed);

        let mut codex_ok = self.watch_dir(
            watcher,
            &self.codex_root.raw.clone(),
            RecursiveMode::NonRecursive,
        );
        for subdir in [
            self.codex_archived.raw.clone(),
            self.codex_sessions.raw.clone(),
        ] {
            if subdir.is_dir() {
                codex_ok &= self.watch_dir(watcher, &subdir, RecursiveMode::Recursive);
            }
        }
        fallback.codex.store(!codex_ok, Ordering::Relaxed);

        let mut dsh_ok = self.watch_dir(
            watcher,
            &self.dsh_root.raw.clone(),
            RecursiveMode::NonRecursive,
        );
        let dsh_storages = self.dsh_storages.raw.clone();
        if dsh_storages.is_dir() {
            dsh_ok &= self.watch_dir(watcher, &dsh_storages, RecursiveMode::NonRecursive);
        }
        fallback.dsh.store(!dsh_ok, Ordering::Relaxed);
    }

    fn attach_dynamic(&mut self, watcher: &mut RecommendedWatcher, fallback: &WatchFallback) {
        let claude_sessions = self.claude_sessions.raw.clone();
        if claude_sessions.is_dir() && !self.watched.contains(&claude_sessions) {
            self.claude_sessions.refresh();
            if !self.watch_dir(watcher, &claude_sessions, RecursiveMode::NonRecursive) {
                fallback.claude.store(true, Ordering::Relaxed);
            }
        }
        for pair in &mut self.claude_desktop_dirs {
            let dir = pair.raw.clone();
            if dir.is_dir() && !self.watched.contains(&dir) {
                pair.refresh();
                if !watcher.watch(&dir, RecursiveMode::Recursive).is_ok() {
                    fallback.claude.store(true, Ordering::Relaxed);
                } else {
                    self.watched.insert(dir);
                }
            }
        }
        for pair in [&mut self.codex_archived, &mut self.codex_sessions] {
            let dir = pair.raw.clone();
            if dir.is_dir() && !self.watched.contains(&dir) {
                pair.refresh();
                if watcher.watch(&dir, RecursiveMode::Recursive).is_ok() {
                    self.watched.insert(dir);
                } else {
                    fallback.codex.store(true, Ordering::Relaxed);
                }
            }
        }
        let dsh_storages = self.dsh_storages.raw.clone();
        if dsh_storages.is_dir() && !self.watched.contains(&dsh_storages) {
            self.dsh_storages.refresh();
            if !self.watch_dir(watcher, &dsh_storages, RecursiveMode::NonRecursive) {
                fallback.dsh.store(true, Ordering::Relaxed);
            }
        }
    }

    fn classify(&self, event: &Event) -> Dirty {
        if matches!(event.kind, EventKind::Access(_)) {
            return Dirty::default();
        }
        let mut dirty = Dirty::default();
        let data_only = matches!(
            event.kind,
            EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_))
        );
        for path in &event.paths {
            if self.dsh_storages.contains(path) || self.dsh_workspace.equals(path) {
                dirty.dsh = true;
            }
            if self.codex_index.equals(path) || self.codex_archived.contains(path) {
                dirty.codex = true;
            } else if self.codex_sessions.contains(path) {
                // Ignore transcript streaming writes inside active rollouts;
                // only creation, deletion, or renames affect archive/desktop state.
                if !data_only || self.codex_sessions.equals(path) {
                    dirty.codex = true;
                }
            }
            if self.claude_sessions.contains(path)
                || self
                    .claude_desktop_dirs
                    .iter()
                    .any(|dir| dir.contains(path))
            {
                dirty.claude = true;
            }
        }
        dirty
    }
}

pub fn start(
    ctx: AppContext,
    state: Arc<Mutex<Store>>,
    db: Arc<Database>,
    shutdown: Arc<AtomicBool>,
    last_prune: Arc<Mutex<Instant>>,
    log: fn(std::fmt::Arguments<'_>),
) -> (Option<WatcherHandle>, Arc<WatchFallback>) {
    let fallback = Arc::new(WatchFallback::default());
    let (tx, rx) = mpsc::channel();
    let event_tx = tx.clone();
    let mut watcher = match ::notify::recommended_watcher(move |res| {
        let _ = event_tx.send(WatchMsg::Event(res));
    }) {
        Ok(watcher) => watcher,
        Err(err) => {
            log(format_args!(
                "filesystem watcher unavailable ({err}); using lazy discovery fallback"
            ));
            return (None, Arc::new(WatchFallback::all_enabled()));
        }
    };

    let mut targets = WatchTargets::new(&ctx);
    targets.attach_initial(&mut watcher, &fallback);

    let thread_fallback = fallback.clone();
    let thread = thread::spawn(move || {
        // Keep the OS watcher alive inside this thread so it can attach
        // watches to newly created subdirectories and drop cleanly on Stop.
        let mut watcher = watcher;
        loop {
            let first = match rx.recv() {
                Ok(WatchMsg::Stop) | Err(_) => break,
                Ok(WatchMsg::Event(event)) => event,
            };
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            let mut dirty = process_msg(first, &mut targets, &mut watcher, &thread_fallback, log);
            if !dirty.any() {
                continue;
            }
            let deadline = Instant::now() + COALESCE;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match rx.recv_timeout(remaining) {
                    Ok(WatchMsg::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Ok(WatchMsg::Event(event)) => {
                        dirty.merge(process_msg(
                            event,
                            &mut targets,
                            &mut watcher,
                            &thread_fallback,
                            log,
                        ));
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => break,
                }
            }
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            apply_dirty(&ctx, dirty, &state, &db, &shutdown, &last_prune);
        }
    });

    (
        Some(WatcherHandle {
            tx,
            thread: Some(thread),
        }),
        fallback,
    )
}

fn process_msg(
    event: ::notify::Result<Event>,
    targets: &mut WatchTargets,
    watcher: &mut RecommendedWatcher,
    fallback: &WatchFallback,
    log: fn(std::fmt::Arguments<'_>),
) -> Dirty {
    match event {
        Ok(event) => {
            targets.attach_dynamic(watcher, fallback);
            targets.classify(&event)
        }
        Err(err) => {
            log(format_args!("watcher error: {err}"));
            Dirty {
                claude: !fallback.claude.load(Ordering::Relaxed),
                codex: !fallback.codex.load(Ordering::Relaxed),
                dsh: !fallback.dsh.load(Ordering::Relaxed),
            }
        }
    }
}

fn apply_dirty(
    ctx: &AppContext,
    dirty: Dirty,
    state: &Mutex<Store>,
    db: &Database,
    shutdown: &AtomicBool,
    last_prune: &Mutex<Instant>,
) {
    if dirty.dsh {
        let quiet = crate::store::read_quiet(ctx);
        if let Ok(mut store) = state.lock() {
            store.quiet = quiet;
        }
    }
    if dirty.codex {
        run_codex_discover(ctx, state, db, shutdown, last_prune);
    }
    if dirty.claude {
        let snapshot = providers::claude::fetch_discovery(ctx, true);
        apply_claude_snapshot(ctx, &snapshot, state, db, shutdown, last_prune);
    }
}

pub fn refresh_for_query(
    ctx: &AppContext,
    fallback: &WatchFallback,
    state: &Mutex<Store>,
    db: &Database,
    shutdown: &AtomicBool,
    last_prune: &Mutex<Instant>,
) {
    // Metadata-cached quiet-set read (single stat when unchanged) so newly
    // archived DSH sessions hide immediately even within the coalesce window.
    let quiet = crate::store::read_quiet(ctx);
    if let Ok(mut store) = state.lock() {
        store.quiet = quiet;
    }
    if fallback.codex.load(Ordering::Relaxed) {
        run_codex_discover(ctx, state, db, shutdown, last_prune);
    } else if let Ok(mut store) = state.lock()
        && !shutdown.load(Ordering::Acquire)
        && let Some(bucket) = store.hooks.get_mut("codex")
        && providers::codex::refresh_titles(ctx, bucket)
    {
        // Metadata-cached stat on session_index.jsonl catches appends on
        // still-open file descriptors where macOS FSEvents defers events.
        persist_discovered(db, &mut store, "codex", last_prune);
    }
    if fallback.claude.load(Ordering::Relaxed) {
        let snapshot = providers::claude::fetch_discovery(ctx, false);
        apply_claude_snapshot(ctx, &snapshot, state, db, shutdown, last_prune);
    }
}

fn run_codex_discover(
    ctx: &AppContext,
    state: &Mutex<Store>,
    db: &Database,
    shutdown: &AtomicBool,
    last_prune: &Mutex<Instant>,
) {
    let Some(discovery) = providers::lookup("codex").and_then(|p| p.discovery()) else {
        return;
    };
    let Ok(mut store) = state.lock() else {
        return;
    };
    if shutdown.load(Ordering::Acquire) {
        return;
    }
    let bucket = store.hooks.entry("codex".into()).or_default();
    if !discovery.discover(ctx, bucket) {
        return;
    }
    persist_discovered(db, &mut store, "codex", last_prune);
}

fn apply_claude_snapshot(
    ctx: &AppContext,
    snapshot: &providers::claude::ClaudeDiscovery,
    state: &Mutex<Store>,
    db: &Database,
    shutdown: &AtomicBool,
    last_prune: &Mutex<Instant>,
) {
    let Ok(mut store) = state.lock() else {
        return;
    };
    if shutdown.load(Ordering::Acquire) {
        return;
    }
    let bucket = store.hooks.entry("claude".into()).or_default();
    if !providers::claude::apply_discovery(ctx, bucket, snapshot) {
        return;
    }
    persist_discovered(db, &mut store, "claude", last_prune);
}

fn persist_discovered(
    db: &Database,
    store: &mut Store,
    provider: &str,
    last_prune: &Mutex<Instant>,
) {
    if maybe_prune(store, last_prune) {
        let _ = db::persist_all(db, store);
    } else {
        let _ = db::persist_change(
            db,
            store,
            &Change::Hooks {
                provider: provider.into(),
            },
        );
    }
}

pub(crate) fn maybe_prune(store: &mut Store, last_prune: &Mutex<Instant>) -> bool {
    let Ok(mut last) = last_prune.lock() else {
        return false;
    };
    if last.elapsed() < PRUNE_INTERVAL {
        return false;
    }
    *last = Instant::now();
    store.prune(now_ms(), SESSION_RETENTION)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::notify::event::{AccessKind, CreateKind, DataChange, RemoveKind};
    use tempfile::tempdir;

    #[test]
    fn classifies_provider_events_and_ignores_codex_streaming_writes() {
        let root = tempdir().unwrap();
        let ctx = AppContext::for_test(root.path(), &root.path().join("agent-berth"));
        std::fs::create_dir_all(ctx.codex_home.join("sessions")).unwrap();
        std::fs::create_dir_all(ctx.codex_home.join("archived_sessions")).unwrap();
        std::fs::create_dir_all(ctx.claude_config_dir.join("sessions")).unwrap();
        std::fs::create_dir_all(ctx.dsh_home.join("storages")).unwrap();
        let targets = WatchTargets::new(&ctx);

        let index_event = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(ctx.codex_home.join("session_index.jsonl"));
        assert_eq!(
            targets.classify(&index_event),
            Dirty {
                claude: false,
                codex: true,
                dsh: false,
            }
        );

        let streaming = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(ctx.codex_home.join("sessions/rollout-abc.jsonl"));
        assert_eq!(targets.classify(&streaming), Dirty::default());

        let removed = Event::new(EventKind::Remove(RemoveKind::File))
            .add_path(ctx.codex_home.join("sessions/rollout-abc.jsonl"));
        assert!(targets.classify(&removed).codex);

        let archived = Event::new(EventKind::Create(CreateKind::File))
            .add_path(ctx.codex_home.join("archived_sessions/rollout-abc.jsonl"));
        assert!(targets.classify(&archived).codex);

        let claude_reg = Event::new(EventKind::Create(CreateKind::File))
            .add_path(ctx.claude_config_dir.join("sessions/123.json"));
        assert!(targets.classify(&claude_reg).claude);

        let dsh_ws = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(ctx.dsh_home.join("storages/workspace.json"));
        assert!(targets.classify(&dsh_ws).dsh);

        let access = Event::new(EventKind::Access(AccessKind::Read))
            .add_path(ctx.dsh_home.join("storages/workspace.json"));
        assert_eq!(targets.classify(&access), Dirty::default());
    }
}
