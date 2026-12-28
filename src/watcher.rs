use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ::notify::event::ModifyKind;
use ::notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::db::{self, DbWrite};
use crate::paths::Context as AppContext;
use crate::providers;
use crate::server::{DbWriterHandle, WakeHandle};
use crate::store::{Change, SESSION_RETENTION, Store, now_ms};

const COALESCE: Duration = Duration::from_millis(100);
const RECONCILE_GRACE: Duration = Duration::from_secs(2);
const CLAUDE_RETRY_BASE: Duration = Duration::from_secs(3);
const CLAUDE_QUERY_RETRY_COOLDOWN: Duration = Duration::from_secs(10);
const MAX_CLAUDE_RETRIES: u8 = 3;
pub(crate) const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Default)]
pub struct WatchFallback {
    pub claude: AtomicBool,
    pub codex: AtomicBool,
    pub dsh: AtomicBool,
    pub claude_retry: AtomicBool,
}

impl WatchFallback {
    pub fn all_enabled() -> Self {
        Self {
            claude: AtomicBool::new(true),
            codex: AtomicBool::new(true),
            dsh: AtomicBool::new(true),
            claude_retry: AtomicBool::new(false),
        }
    }
}

enum WatchMsg {
    Event(::notify::Result<Event>),
    Reconcile(String),
    QueryRetryClaude,
    Stop,
}

#[derive(Default, Clone, Copy)]
struct PendingReconcile {
    codex: Option<Instant>,
    claude: Option<Instant>,
}

impl PendingReconcile {
    fn schedule(&mut self, provider: &str, now: Instant) {
        // Keep the earliest pending deadline per provider so steady hook
        // traffic from any session cannot postpone reconciliation indefinitely.
        match provider {
            "codex" => {
                self.codex.get_or_insert(now + RECONCILE_GRACE);
            }
            "claude" => {
                self.claude.get_or_insert(now + RECONCILE_GRACE);
            }
            _ => {}
        }
    }

    fn earliest(&self) -> Option<Instant> {
        match (self.codex, self.claude) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn take_due(&mut self, now: Instant) -> Dirty {
        let mut due = Dirty::default();
        if self.codex.is_some_and(|at| now >= at) {
            self.codex = None;
            due.codex = true;
        }
        if self.claude.is_some_and(|at| now >= at) {
            self.claude = None;
            due.claude = true;
        }
        due
    }
}

pub struct PreparedWatcher {
    ctx: AppContext,
    watcher: RecommendedWatcher,
    targets: WatchTargets,
    fallback: Arc<WatchFallback>,
    tx: mpsc::Sender<WatchMsg>,
    rx: mpsc::Receiver<WatchMsg>,
    log: fn(std::fmt::Arguments<'_>),
}

impl PreparedWatcher {
    pub fn spawn(
        self,
        state: Arc<RwLock<Store>>,
        db_writer: DbWriterHandle,
        wake: WakeHandle,
        shutdown: Arc<AtomicBool>,
        last_prune: Arc<Mutex<Instant>>,
    ) -> WatcherHandle {
        let PreparedWatcher {
            ctx,
            mut watcher,
            mut targets,
            fallback,
            tx,
            rx,
            log,
        } = self;

        let thread = thread::spawn(move || {
            let mut pending_reconcile = PendingReconcile::default();
            let mut claude_retry: Option<(Instant, u8)> = None;
            let mut last_claude_attempt: Option<Instant> = None;
            if fallback.claude_retry.load(Ordering::Relaxed) {
                last_claude_attempt = Some(Instant::now());
                claude_retry = Some((Instant::now() + CLAUDE_RETRY_BASE, 0));
            }

            loop {
                let next_deadline = match (pending_reconcile.earliest(), claude_retry) {
                    (Some(a), Some((b, _))) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some((b, _))) => Some(b),
                    (None, None) => None,
                };
                let msg = match next_deadline {
                    None => match rx.recv() {
                        Ok(msg) => Some(msg),
                        Err(_) => break,
                    },
                    Some(deadline) => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            None
                        } else {
                            match rx.recv_timeout(remaining) {
                                Ok(msg) => Some(msg),
                                Err(mpsc::RecvTimeoutError::Timeout) => None,
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                    }
                };
                if shutdown.load(Ordering::Acquire) {
                    break;
                }

                let mut fs_dirty = Dirty::default();
                let mut query_retry_claude = false;
                if let Some(msg) = msg {
                    match msg {
                        WatchMsg::Stop => break,
                        WatchMsg::Reconcile(provider) => {
                            fs_dirty.merge(targets.reconcile_watches(&mut watcher, &fallback));
                            pending_reconcile.schedule(&provider, Instant::now());
                        }
                        WatchMsg::QueryRetryClaude => {
                            query_retry_claude = true;
                        }
                        WatchMsg::Event(event) => {
                            fs_dirty.merge(process_msg(
                                event,
                                &mut targets,
                                &mut watcher,
                                &fallback,
                                log,
                            ));
                        }
                    }
                }

                if fs_dirty.any() {
                    let deadline = Instant::now() + COALESCE;
                    loop {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        match rx.recv_timeout(remaining) {
                            Ok(WatchMsg::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                                return;
                            }
                            Ok(WatchMsg::Reconcile(provider)) => {
                                fs_dirty.merge(targets.reconcile_watches(&mut watcher, &fallback));
                                pending_reconcile.schedule(&provider, Instant::now());
                            }
                            Ok(WatchMsg::QueryRetryClaude) => {
                                query_retry_claude = true;
                            }
                            Ok(WatchMsg::Event(event)) => {
                                fs_dirty.merge(process_msg(
                                    event,
                                    &mut targets,
                                    &mut watcher,
                                    &fallback,
                                    log,
                                ));
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => break,
                        }
                    }
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let failed_claude = apply_dirty(
                        &ctx,
                        fs_dirty,
                        &state,
                        &db_writer,
                        &wake,
                        &shutdown,
                        &last_prune,
                        &fallback,
                    );
                    if fs_dirty.claude {
                        last_claude_attempt = Some(Instant::now());
                        update_claude_retry(&mut claude_retry, &fallback, failed_claude);
                        query_retry_claude = false;
                    }
                }

                let now = Instant::now();
                let due = pending_reconcile.take_due(now);
                if due.codex {
                    run_codex_discover(&ctx, &state, &db_writer, &wake, &shutdown, &last_prune);
                }
                if due.claude {
                    run_claude_archive_reconcile(
                        &ctx,
                        &state,
                        &db_writer,
                        &wake,
                        &shutdown,
                        &last_prune,
                    );
                }
                if let Some((deadline, attempt)) = claude_retry
                    && now >= deadline
                {
                    claude_retry = None;
                    last_claude_attempt = Some(Instant::now());
                    let snapshot = providers::claude::fetch_discovery(&ctx, true);
                    let failed = snapshot.agents_failed();
                    apply_claude_snapshot(
                        &ctx,
                        &snapshot,
                        &state,
                        &db_writer,
                        &wake,
                        &shutdown,
                        &last_prune,
                    );
                    if failed {
                        fallback.claude_retry.store(true, Ordering::Relaxed);
                        let next_attempt = attempt + 1;
                        if next_attempt < MAX_CLAUDE_RETRIES {
                            let delay = CLAUDE_RETRY_BASE.saturating_mul(
                                1u32.checked_shl(u32::from(next_attempt)).unwrap_or(8),
                            );
                            claude_retry = Some((Instant::now() + delay, next_attempt));
                        }
                    } else {
                        fallback.claude_retry.store(false, Ordering::Relaxed);
                    }
                } else if query_retry_claude
                    && fallback.claude_retry.load(Ordering::Relaxed)
                    && claude_retry.is_none()
                    && last_claude_attempt
                        .is_none_or(|at| at.elapsed() >= CLAUDE_QUERY_RETRY_COOLDOWN)
                {
                    last_claude_attempt = Some(Instant::now());
                    let snapshot = providers::claude::fetch_discovery(&ctx, true);
                    let failed = snapshot.agents_failed();
                    apply_claude_snapshot(
                        &ctx,
                        &snapshot,
                        &state,
                        &db_writer,
                        &wake,
                        &shutdown,
                        &last_prune,
                    );
                    fallback.claude_retry.store(failed, Ordering::Relaxed);
                }
            }
        });

        WatcherHandle {
            tx,
            thread: Some(thread),
        }
    }
}

fn update_claude_retry(
    claude_retry: &mut Option<(Instant, u8)>,
    fallback: &WatchFallback,
    failed: bool,
) {
    if failed {
        fallback.claude_retry.store(true, Ordering::Relaxed);
        *claude_retry = Some((Instant::now() + CLAUDE_RETRY_BASE, 0));
    } else {
        fallback.claude_retry.store(false, Ordering::Relaxed);
        *claude_retry = None;
    }
}

#[derive(Clone)]
pub struct WatcherNotifier {
    tx: mpsc::Sender<WatchMsg>,
}

impl WatcherNotifier {
    pub fn schedule_reconcile(&self, provider: &str) {
        if matches!(provider, "codex" | "claude") {
            let _ = self.tx.send(WatchMsg::Reconcile(provider.to_string()));
        }
    }

    pub fn trigger_claude_retry(&self) {
        let _ = self.tx.send(WatchMsg::QueryRetryClaude);
    }
}

pub struct WatcherHandle {
    tx: mpsc::Sender<WatchMsg>,
    thread: Option<JoinHandle<()>>,
}

impl WatcherHandle {
    pub fn notifier(&self) -> WatcherNotifier {
        WatcherNotifier {
            tx: self.tx.clone(),
        }
    }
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
    fn all() -> Self {
        Self {
            claude: true,
            codex: true,
            dsh: true,
        }
    }

    fn any(self) -> bool {
        self.claude || self.codex || self.dsh
    }

    fn merge(&mut self, other: Self) {
        self.claude |= other.claude;
        self.codex |= other.codex;
        self.dsh |= other.dsh;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirId {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

fn dir_id(path: &Path) -> Option<DirId> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(DirId {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(DirId {})
    }
}

struct WatchTargets {
    claude_root: PathPair,
    claude_sessions: PathPair,
    claude_jobs: PathPair,
    claude_desktop_dirs: Vec<PathPair>,
    codex_root: PathPair,
    codex_index: PathPair,
    codex_archived: PathPair,
    codex_sessions: PathPair,
    dsh_root: PathPair,
    dsh_storages: PathPair,
    dsh_workspace: PathPair,
    watched: HashMap<PathBuf, DirId>,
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
            claude_jobs: PathPair::new(ctx.claude_config_dir.join("jobs")),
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
            watched: HashMap::new(),
        }
    }

    /// Returns `(ok, newly_attached)`.
    fn watch_dir(
        &mut self,
        watcher: &mut RecommendedWatcher,
        path: &Path,
        mode: RecursiveMode,
    ) -> (bool, bool) {
        let Some(id) = dir_id(path) else {
            return (false, false);
        };
        if self.watched.get(path) == Some(&id) {
            return (true, false);
        }
        if self.watched.remove(path).is_some() {
            let _ = watcher.unwatch(path);
        }
        match watcher.watch(path, mode) {
            Ok(()) => {
                self.watched.insert(path.to_path_buf(), id);
                (true, true)
            }
            Err(_) => (false, false),
        }
    }

    fn invalidate_removed(&mut self, watcher: &mut RecommendedWatcher, event: &Event) {
        if !matches!(
            event.kind,
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        ) {
            return;
        }
        let stale: Vec<PathBuf> = self
            .watched
            .keys()
            .filter(|watched| {
                let canonical = canonicalize_best_effort(watched);
                event.paths.iter().any(|ev| {
                    watched.starts_with(ev)
                        || canonical.starts_with(ev)
                        || ev == watched.as_path()
                        || ev == canonical.as_path()
                })
            })
            .cloned()
            .collect();
        for path in stale {
            let _ = watcher.unwatch(&path);
            self.watched.remove(&path);
        }
    }

    fn prune_dead_watches(&mut self, watcher: &mut RecommendedWatcher) {
        let dead: Vec<PathBuf> = self
            .watched
            .iter()
            .filter(|(path, old_id)| dir_id(path) != Some(**old_id))
            .map(|(path, _)| path.clone())
            .collect();
        for path in dead {
            let _ = watcher.unwatch(&path);
            self.watched.remove(&path);
        }
    }

    /// Re-attaches any missing or replaced watches and returns a [`Dirty`] set
    /// for providers that gained a watch or transitioned out of fallback, so
    /// files written while unwatched are discovered immediately.
    fn reconcile_watches(
        &mut self,
        watcher: &mut RecommendedWatcher,
        fallback: &WatchFallback,
    ) -> Dirty {
        self.prune_dead_watches(watcher);

        let was_claude_fallback = fallback.claude.load(Ordering::Relaxed);
        let was_codex_fallback = fallback.codex.load(Ordering::Relaxed);
        let was_dsh_fallback = fallback.dsh.load(Ordering::Relaxed);

        self.claude_root.refresh();
        let claude_root = self.claude_root.raw.clone();
        let (mut claude_ok, mut claude_attached) =
            self.watch_dir(watcher, &claude_root, RecursiveMode::NonRecursive);
        let claude_sessions = self.claude_sessions.raw.clone();
        if claude_sessions.is_dir() {
            self.claude_sessions.refresh();
            let (ok, attached) =
                self.watch_dir(watcher, &claude_sessions, RecursiveMode::NonRecursive);
            claude_ok &= ok;
            claude_attached |= attached;
        }
        let claude_jobs = self.claude_jobs.raw.clone();
        if claude_jobs.is_dir() {
            self.claude_jobs.refresh();
            let (ok, attached) = self.watch_dir(watcher, &claude_jobs, RecursiveMode::Recursive);
            claude_ok &= ok;
            claude_attached |= attached;
        }
        let desktop_dirs: Vec<PathBuf> = self
            .claude_desktop_dirs
            .iter_mut()
            .map(|pair| {
                pair.refresh();
                pair.raw.clone()
            })
            .collect();
        for dir in desktop_dirs {
            if dir.is_dir() {
                let (ok, attached) = self.watch_dir(watcher, &dir, RecursiveMode::Recursive);
                claude_ok &= ok;
                claude_attached |= attached;
            } else if let Some(parent) = dir.parent()
                && parent.is_dir()
            {
                let _ = self.watch_dir(watcher, parent, RecursiveMode::NonRecursive);
            }
        }
        fallback.claude.store(!claude_ok, Ordering::Relaxed);

        self.codex_root.refresh();
        self.codex_index.refresh();
        let codex_root = self.codex_root.raw.clone();
        let (mut codex_ok, mut codex_attached) =
            self.watch_dir(watcher, &codex_root, RecursiveMode::NonRecursive);
        let codex_archived = self.codex_archived.raw.clone();
        if codex_archived.is_dir() {
            self.codex_archived.refresh();
            let (ok, attached) = self.watch_dir(watcher, &codex_archived, RecursiveMode::Recursive);
            codex_ok &= ok;
            codex_attached |= attached;
        }
        let codex_sessions = self.codex_sessions.raw.clone();
        if codex_sessions.is_dir() {
            self.codex_sessions.refresh();
            let (ok, attached) = self.watch_dir(watcher, &codex_sessions, RecursiveMode::Recursive);
            codex_ok &= ok;
            codex_attached |= attached;
        }
        fallback.codex.store(!codex_ok, Ordering::Relaxed);

        self.dsh_root.refresh();
        let dsh_root = self.dsh_root.raw.clone();
        let (mut dsh_ok, mut dsh_attached) =
            self.watch_dir(watcher, &dsh_root, RecursiveMode::NonRecursive);
        let dsh_storages = self.dsh_storages.raw.clone();
        if dsh_storages.is_dir() {
            self.dsh_storages.refresh();
            self.dsh_workspace.refresh();
            let (ok, attached) =
                self.watch_dir(watcher, &dsh_storages, RecursiveMode::NonRecursive);
            dsh_ok &= ok;
            dsh_attached |= attached;
        }
        fallback.dsh.store(!dsh_ok, Ordering::Relaxed);

        Dirty {
            claude: claude_attached || (was_claude_fallback && claude_ok),
            codex: codex_attached || (was_codex_fallback && codex_ok),
            dsh: dsh_attached || (was_dsh_fallback && dsh_ok),
        }
    }

    fn is_claude_job_state(&self, path: &Path) -> bool {
        let Ok(rel) = path
            .strip_prefix(&self.claude_jobs.raw)
            .or_else(|_| path.strip_prefix(&self.claude_jobs.canonical))
        else {
            return false;
        };
        if rel.as_os_str().is_empty() {
            return true;
        }
        if rel.file_name() == Some(OsStr::new("timeline.jsonl"))
            || rel
                .components()
                .any(|component| component.as_os_str() == OsStr::new("tmp"))
        {
            return false;
        }
        if rel.file_name() == Some(OsStr::new("state.json")) {
            return true;
        }
        rel.components().count() == 1
    }

    fn classify(&self, event: &Event) -> Dirty {
        if event.need_rescan() {
            return Dirty::all();
        }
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
                || self.is_claude_job_state(path)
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

/// Attaches OS watches before initial startup discovery so changes made during
/// startup are queued in the channel and processed once [`PreparedWatcher::spawn`]
/// starts the watcher thread.
pub fn prepare(
    ctx: AppContext,
    log: fn(std::fmt::Arguments<'_>),
) -> (Option<PreparedWatcher>, Arc<WatchFallback>) {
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
    let _ = targets.reconcile_watches(&mut watcher, &fallback);

    (
        Some(PreparedWatcher {
            ctx,
            watcher,
            targets,
            fallback: fallback.clone(),
            tx,
            rx,
            log,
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
            targets.invalidate_removed(watcher, &event);
            let mut dirty = targets.reconcile_watches(watcher, fallback);
            dirty.merge(targets.classify(&event));
            dirty
        }
        Err(err) => {
            log(format_args!("watcher error: {err}"));
            let _ = targets.reconcile_watches(watcher, fallback);
            Dirty::all()
        }
    }
}

/// Returns true when a Claude `agents --json` fetch failed and needs a retry.
#[allow(clippy::too_many_arguments)]
fn apply_dirty(
    ctx: &AppContext,
    dirty: Dirty,
    state: &RwLock<Store>,
    db_writer: &DbWriterHandle,
    wake: &WakeHandle,
    shutdown: &AtomicBool,
    last_prune: &Mutex<Instant>,
    fallback: &WatchFallback,
) -> bool {
    if dirty.dsh {
        let quiet = crate::store::read_quiet(ctx);
        let changed = state
            .read()
            .map(|store| store.quiet != quiet)
            .unwrap_or(false);
        if changed
            && let Ok(mut store) = state.write()
            && store.set_quiet(quiet)
        {
            wake.wake();
        }
    }
    if dirty.codex {
        run_codex_discover(ctx, state, db_writer, wake, shutdown, last_prune);
    }
    if dirty.claude {
        let snapshot = providers::claude::fetch_discovery(ctx, true);
        let failed = snapshot.agents_failed();
        apply_claude_snapshot(ctx, &snapshot, state, db_writer, wake, shutdown, last_prune);
        fallback.claude_retry.store(failed, Ordering::Relaxed);
        return failed;
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub fn refresh_for_query(
    ctx: &AppContext,
    fallback: &WatchFallback,
    notifier: Option<&WatcherNotifier>,
    state: &RwLock<Store>,
    db_writer: &DbWriterHandle,
    wake: &WakeHandle,
    shutdown: &AtomicBool,
    last_prune: &Mutex<Instant>,
) {
    // Metadata-cached quiet-set read (single stat when unchanged) so newly
    // archived DSH sessions hide immediately even within the coalesce window.
    let quiet = crate::store::read_quiet(ctx);
    let quiet_changed = state
        .read()
        .map(|store| store.quiet != quiet)
        .unwrap_or(false);
    if quiet_changed
        && let Ok(mut store) = state.write()
        && store.set_quiet(quiet)
    {
        wake.wake();
    }
    if fallback.codex.load(Ordering::Relaxed) {
        run_codex_discover(ctx, state, db_writer, wake, shutdown, last_prune);
    } else {
        let needs_titles = state
            .read()
            .ok()
            .and_then(|store| {
                store
                    .hooks
                    .get("codex")
                    .map(|bucket| providers::codex::needs_title_refresh(ctx, bucket))
            })
            .unwrap_or(false);
        if needs_titles && !shutdown.load(Ordering::Acquire) {
            let mut changed = false;
            if let Ok(mut store) = state.write()
                && !shutdown.load(Ordering::Acquire)
                && let Some(change) = store.apply_hooks_discovery("codex", |bucket| {
                    providers::codex::refresh_titles(ctx, bucket)
                })
            {
                let write = build_discovered_write(&mut store, &change, db_writer, last_prune);
                db_writer.submit_detached(write);
                changed = true;
            }
            if changed {
                wake.wake();
            }
        }
    }
    if fallback.claude.load(Ordering::Relaxed) {
        // Non-blocking stale-while-revalidate + cooldown in list_agents_cached.
        let snapshot = providers::claude::fetch_discovery(ctx, false);
        apply_claude_snapshot(ctx, &snapshot, state, db_writer, wake, shutdown, last_prune);
    } else if fallback.claude_retry.load(Ordering::Relaxed) {
        // Retry asynchronously on the watcher thread (rate-limited by
        // CLAUDE_QUERY_RETRY_COOLDOWN) so List*/Stats requests never block.
        if let Some(notifier) = notifier {
            notifier.trigger_claude_retry();
        } else {
            let snapshot = providers::claude::fetch_discovery(ctx, false);
            apply_claude_snapshot(ctx, &snapshot, state, db_writer, wake, shutdown, last_prune);
        }
    }
}

fn run_codex_discover(
    ctx: &AppContext,
    state: &RwLock<Store>,
    db_writer: &DbWriterHandle,
    wake: &WakeHandle,
    shutdown: &AtomicBool,
    last_prune: &Mutex<Instant>,
) {
    let Some(discovery) = providers::lookup("codex").and_then(|p| p.discovery()) else {
        return;
    };
    {
        let Ok(mut store) = state.write() else {
            return;
        };
        if shutdown.load(Ordering::Acquire) {
            return;
        }
        let Some(change) =
            store.apply_hooks_discovery("codex", |bucket| discovery.discover(ctx, bucket))
        else {
            return;
        };
        let write = build_discovered_write(&mut store, &change, db_writer, last_prune);
        db_writer.submit_detached(write);
    }
    wake.wake();
}

fn run_claude_archive_reconcile(
    ctx: &AppContext,
    state: &RwLock<Store>,
    db_writer: &DbWriterHandle,
    wake: &WakeHandle,
    shutdown: &AtomicBool,
    last_prune: &Mutex<Instant>,
) {
    {
        let Ok(mut store) = state.write() else {
            return;
        };
        if shutdown.load(Ordering::Acquire) {
            return;
        }
        let Some(change) = store.apply_hooks_discovery("claude", |bucket| {
            providers::claude::drop_archived_only(ctx, bucket)
        }) else {
            return;
        };
        let write = build_discovered_write(&mut store, &change, db_writer, last_prune);
        db_writer.submit_detached(write);
    }
    wake.wake();
}

fn apply_claude_snapshot(
    ctx: &AppContext,
    snapshot: &providers::claude::ClaudeDiscovery,
    state: &RwLock<Store>,
    db_writer: &DbWriterHandle,
    wake: &WakeHandle,
    shutdown: &AtomicBool,
    last_prune: &Mutex<Instant>,
) {
    {
        let Ok(mut store) = state.write() else {
            return;
        };
        if shutdown.load(Ordering::Acquire) {
            return;
        }
        let Some(change) = store.apply_hooks_discovery("claude", |bucket| {
            providers::claude::apply_discovery(ctx, bucket, snapshot)
        }) else {
            return;
        };
        let write = build_discovered_write(&mut store, &change, db_writer, last_prune);
        db_writer.submit_detached(write);
    }
    wake.wake();
}

fn build_discovered_write(
    store: &mut Store,
    change: &Change,
    db_writer: &DbWriterHandle,
    last_prune: &Mutex<Instant>,
) -> DbWrite {
    if db_writer.is_dirty() || maybe_prune(store, last_prune) {
        DbWrite::Full(Box::new(db::snapshot_all(store)))
    } else {
        DbWrite::batch(db::batch_for_change(store, change))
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
    use ::notify::event::{AccessKind, CreateKind, DataChange, Flag, RemoveKind};
    use tempfile::tempdir;

    #[test]
    fn classifies_provider_events_and_ignores_codex_streaming_writes() {
        let root = tempdir().unwrap();
        let ctx = AppContext::for_test(root.path(), &root.path().join("agent-berth"));
        std::fs::create_dir_all(ctx.codex_home.join("sessions")).unwrap();
        std::fs::create_dir_all(ctx.codex_home.join("archived_sessions")).unwrap();
        std::fs::create_dir_all(ctx.claude_config_dir.join("sessions")).unwrap();
        std::fs::create_dir_all(ctx.claude_config_dir.join("jobs/job-1")).unwrap();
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

        let job_state = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(ctx.claude_config_dir.join("jobs/job-1/state.json"));
        assert!(targets.classify(&job_state).claude);

        let job_timeline = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(ctx.claude_config_dir.join("jobs/job-1/timeline.jsonl"));
        assert_eq!(targets.classify(&job_timeline), Dirty::default());

        let job_tmp = Event::new(EventKind::Create(CreateKind::File))
            .add_path(ctx.claude_config_dir.join("jobs/job-1/tmp/scratch.txt"));
        assert_eq!(targets.classify(&job_tmp), Dirty::default());

        let dsh_ws = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
            .add_path(ctx.dsh_home.join("storages/workspace.json"));
        assert!(targets.classify(&dsh_ws).dsh);

        let access = Event::new(EventKind::Access(AccessKind::Read))
            .add_path(ctx.dsh_home.join("storages/workspace.json"));
        assert_eq!(targets.classify(&access), Dirty::default());

        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert_eq!(targets.classify(&rescan), Dirty::all());
    }

    #[test]
    fn reconciles_removed_and_recreated_directories_and_updates_fallback() {
        let root = tempdir().unwrap();
        let ctx = AppContext::for_test(root.path(), &root.path().join("agent-berth"));
        let archived = ctx.codex_home.join("archived_sessions");
        std::fs::create_dir_all(&archived).unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut watcher = ::notify::recommended_watcher(move |res| {
            let _ = tx.send(res);
        })
        .unwrap();
        let fallback = WatchFallback::default();
        let mut targets = WatchTargets::new(&ctx);
        targets.reconcile_watches(&mut watcher, &fallback);
        assert!(!fallback.codex.load(Ordering::Relaxed));
        assert!(targets.watched.contains_key(&archived));

        // Removing the subdirectory drops it from `watched` so recreation re-attaches it.
        std::fs::remove_dir(&archived).unwrap();
        let remove_ev =
            Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(archived.clone());
        targets.invalidate_removed(&mut watcher, &remove_ev);
        targets.reconcile_watches(&mut watcher, &fallback);
        assert!(!targets.watched.contains_key(&archived));

        std::fs::create_dir_all(&archived).unwrap();
        targets.reconcile_watches(&mut watcher, &fallback);
        assert!(targets.watched.contains_key(&archived));

        // Removing the provider root enables fallback until it returns.
        std::fs::remove_dir_all(&ctx.codex_home).unwrap();
        let dirty = targets.reconcile_watches(&mut watcher, &fallback);
        assert!(fallback.codex.load(Ordering::Relaxed));
        assert!(!targets.watched.contains_key(&ctx.codex_home));
        assert!(!dirty.codex);

        std::fs::create_dir_all(&ctx.codex_home).unwrap();
        let dirty = targets.reconcile_watches(&mut watcher, &fallback);
        assert!(!fallback.codex.load(Ordering::Relaxed));
        assert!(targets.watched.contains_key(&ctx.codex_home));
        assert!(dirty.codex);

        // No new watches attached on a steady-state reconcile.
        assert_eq!(
            targets.reconcile_watches(&mut watcher, &fallback),
            Dirty::default()
        );
    }

    #[test]
    fn pending_reconcile_keeps_earliest_deadline_per_provider() {
        let mut pending = PendingReconcile::default();
        let t0 = Instant::now();
        pending.schedule("codex", t0);
        let first_codex = pending.codex.unwrap();

        // Subsequent hooks from either provider must not push back codex's deadline.
        let t1 = t0 + Duration::from_secs(1);
        pending.schedule("codex", t1);
        pending.schedule("claude", t1);
        assert_eq!(pending.codex, Some(first_codex));
        assert_eq!(pending.claude, Some(t1 + RECONCILE_GRACE));
        assert_eq!(pending.earliest(), Some(first_codex));

        // Codex fires at its original deadline while Claude keeps its own.
        let due = pending.take_due(first_codex);
        assert!(due.codex && !due.claude);
        assert!(pending.codex.is_none());
        assert_eq!(pending.claude, Some(t1 + RECONCILE_GRACE));
    }
}
