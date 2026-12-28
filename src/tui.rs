use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ansi_to_tui::IntoText;
use anyhow::{Context as _, Result, bail};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

use crate::duration::{format_duration, parse_duration};
use crate::host::{self, Host};
use crate::hubs::tmux::resolve_session_pane;
use crate::hubs::{self, Hub, Preview};
use crate::ipc::{self, WatchClient, WatchEvent};
use crate::paths::{Context, LabelRoots};
use crate::providers::{self, logo};
use crate::status::{AgentStatus, Source};
use crate::store::{ListedSession, SessionKind};
use crate::tmux::{self, Pane};
use crate::{db, git, list, pick, process, resume, transcript};

const REFRESH: Duration = Duration::from_secs(1);
const IDLE_REFRESH: Duration = Duration::from_secs(30);
const LIVENESS_CHECK: Duration = Duration::from_secs(1);
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(150);
const WATCH_SLICE: Duration = Duration::from_secs(30);
const WATCH_RECONNECT_INITIAL: Duration = Duration::from_millis(250);
const WATCH_RECONNECT_MAX: Duration = Duration::from_secs(2);
const DEFAULT_IDLE: Duration = Duration::from_secs(20 * 60);
const CACHE_CAP: usize = 64;

mod latte {
    use ratatui::style::Color;

    pub const BASE: Color = Color::Rgb(239, 241, 245);
    pub const MANTLE: Color = Color::Rgb(230, 233, 239);
    pub const SURFACE0: Color = Color::Rgb(204, 208, 218);
    pub const SURFACE2: Color = Color::Rgb(172, 176, 190);
    pub const TEXT: Color = Color::Rgb(76, 79, 105);
    pub const SUBTEXT1: Color = Color::Rgb(92, 95, 119);
    pub const MAUVE: Color = Color::Rgb(136, 57, 239);
    pub const RED: Color = Color::Rgb(210, 15, 57);
    pub const GREEN: Color = Color::Rgb(64, 160, 43);
    pub const YELLOW: Color = Color::Rgb(223, 142, 29);
    pub const TEAL: Color = Color::Rgb(23, 146, 153);
    pub const BLUE: Color = Color::Rgb(30, 102, 245);
}

const HINTS: &str = "? help · j/k move · / filter · q quit";

const HELP: &[(&str, &[(&str, &str)])] = &[
    (
        "List",
        &[
            ("j / k, ↓ / ↑", "move selection"),
            ("g a / g r", "active / resumable sessions"),
            ("/", "filter sessions (enter applies, esc clears)"),
            (
                "w t/r/a/s/d/n",
                "group by created/activity/provider/status/directory (n off)",
            ),
            (
                "s t/r/a/s/d",
                "sort by created/activity/provider/status/directory",
            ),
        ],
    ),
    (
        "Session",
        &[
            ("a", "attach or focus"),
            ("r", "resume in tmux"),
            ("d", "delete (y confirms)"),
            ("m", "edit memo"),
            ("M", "message the session"),
            ("I", "toggle idle filter (resumable)"),
        ],
    ),
    (
        "View",
        &[
            ("t", "expand tool and reasoning details"),
            ("=", "zoom preview"),
            ("␣ g g", "open lazygit"),
            ("b r / b p", "open repo / pr in browser"),
            ("?", "toggle this help"),
            ("q / ctrl-c", "quit"),
        ],
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sort {
    Created,
    Activity,
    Provider,
    Status,
    Directory,
}

impl Sort {
    fn label(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Activity => "activity",
            Self::Provider => "provider",
            Self::Status => "status",
            Self::Directory => "directory",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Active,
    Resumable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    Normal,
    Filter,
    Idle,
    Memo,
    Message,
    Confirm,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    G,
    S,
    W,
    Space,
    SpaceG,
    B,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Browse {
    Repo,
    Pr,
}

#[derive(Debug)]
pub(crate) enum Effect {
    None,
    Quit,
    Focus {
        session: Box<ListedSession>,
        hub: Box<dyn Hub>,
    },
    Resume(ListedSession),
    Remove(ListedSession),
    Memo(ListedSession, String),
    Send(ListedSession, String),
    Lazygit(PathBuf),
    Browse(PathBuf, Browse),
}

/// Blocking I/O (db, tmux, git) runs on worker threads so the UI never stalls.
enum Fetch {
    Focus {
        ctx: Box<Context>,
        session: Box<ListedSession>,
        hub: Box<dyn Hub>,
    },
    Send {
        session: Box<ListedSession>,
        message: String,
    },
    Refresh(Box<RefreshRequest>),
    Preview {
        pane_id: String,
        generation: u64,
    },
    Transcript {
        source: transcript::Source,
        reader: Box<transcript::Reader>,
        details: bool,
        generation: u64,
    },
    Git {
        cwd: String,
        generation: u64,
    },
}

struct RefreshRequest {
    ctx: Context,
    resumable: bool,
    idle: Option<Duration>,
    generation: u64,
}

struct Refreshed {
    sessions: Vec<ListedSession>,
    panes: Vec<Pane>,
    /// Listed here so resolving the selection's pane on the UI thread never
    /// has to inspect the OS process table.
    processes: process::Table,
    /// Current branch per unique session cwd, read off the UI thread so `/`
    /// filtering never performs synchronous filesystem walks.
    branches: HashMap<String, Option<String>>,
}

#[derive(Clone)]
struct CachedGit {
    branch: Option<String>,
    info: Option<git::RepoInfo>,
}

struct CachedTranscript {
    generation: u64,
    details: bool,
    content: String,
}

enum Fetched {
    Focus(Result<()>),
    Send {
        label: String,
        result: Result<()>,
    },
    Transcript {
        source: transcript::Source,
        reader: Box<transcript::Reader>,
        content: String,
        details: bool,
        generation: u64,
    },
    Refresh {
        generation: u64,
        result: Result<Refreshed>,
    },
    Preview {
        generation: u64,
        pane_id: String,
        content: Option<String>,
    },
    Git {
        generation: u64,
        cwd: String,
        branch: Option<String>,
        info: Option<git::RepoInfo>,
    },
}

enum UiEvent {
    Terminal(io::Result<Event>),
    Fetched(Fetched),
    StoreChanged,
    WatchState(bool),
}

fn spawn_fetch(tx: &Sender<UiEvent>, fetch: Fetch) {
    let tx = tx.clone();
    thread::spawn(move || {
        let fetched = match fetch {
            Fetch::Focus { ctx, session, hub } => {
                Fetched::Focus(providers::focus(&ctx, hub.as_ref(), &session))
            }
            Fetch::Send { session, message } => {
                let label = format!("{} {}", session.provider, session.session_id);
                let hub = hubs::resolve(&session, hubs::Tmux::lookup);
                Fetched::Send {
                    label,
                    result: providers::send(hub.as_ref(), &session, &message),
                }
            }
            Fetch::Refresh(request) => {
                let RefreshRequest {
                    ctx,
                    resumable,
                    idle,
                    generation,
                } = *request;
                let result = db::query_sessions(&ctx, resumable, idle).map(|sessions| {
                    let mut branches = HashMap::new();
                    for session in &sessions {
                        if let Some(cwd) = session.cwd.as_deref().filter(|cwd| !cwd.is_empty())
                            && !branches.contains_key(cwd)
                        {
                            branches.insert(cwd.to_string(), git::branch(Path::new(cwd)));
                        }
                    }
                    Refreshed {
                        sessions,
                        panes: host::list_panes(),
                        processes: process::Table::snapshot(),
                        branches,
                    }
                });
                Fetched::Refresh { generation, result }
            }
            Fetch::Preview {
                pane_id,
                generation,
            } => {
                let content = host::capture(&pane_id).ok();
                Fetched::Preview {
                    generation,
                    pane_id,
                    content,
                }
            }
            Fetch::Transcript {
                source,
                mut reader,
                details,
                generation,
            } => {
                let content = reader.preview(&source, transcript::Style::conversation(details));
                Fetched::Transcript {
                    source,
                    reader,
                    content,
                    details,
                    generation,
                }
            }
            Fetch::Git { cwd, generation } => {
                let path = Path::new(&cwd);
                let branch = git::branch(path);
                let info = git::repo_info(path);
                Fetched::Git {
                    generation,
                    cwd,
                    branch,
                    info,
                }
            }
        };
        let _ = tx.send(UiEvent::Fetched(fetched));
    });
}

/// Reads terminal events on a dedicated thread and parks after each event
/// until the UI thread finishes handling it, so foreground effects (`attach`,
/// `lazygit`) never race with `crossterm::event::read`.
struct TerminalReader {
    ready_tx: Option<SyncSender<()>>,
    parked: bool,
    thread: Option<JoinHandle<()>>,
}

impl TerminalReader {
    fn spawn(ui_tx: Sender<UiEvent>) -> Self {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(0);
        let thread = thread::spawn(move || {
            loop {
                let ev = event::read();
                let is_err = ev.is_err();
                if ui_tx.send(UiEvent::Terminal(ev)).is_err() || is_err {
                    break;
                }
                if ready_rx.recv().is_err() {
                    break;
                }
            }
        });
        Self {
            ready_tx: Some(ready_tx),
            parked: false,
            thread: Some(thread),
        }
    }

    fn note_received(&mut self) {
        self.parked = true;
    }

    fn resume_reading(&mut self) {
        if self.parked {
            self.parked = false;
            if let Some(tx) = &self.ready_tx {
                let _ = tx.send(());
            }
        }
    }

    fn shutdown(mut self) {
        self.ready_tx = None;
        if self.parked
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}

fn spawn_watch_subscriber(
    ctx: Context,
    ui_tx: Sender<UiEvent>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut backoff = WATCH_RECONNECT_INITIAL;
        let mut connected = false;
        while !stop.load(Ordering::Acquire) {
            let Ok(mut client) = WatchClient::connect(&ctx, ipc::DEFAULT_TIMEOUT) else {
                if connected {
                    connected = false;
                    if ui_tx.send(UiEvent::WatchState(false)).is_err() {
                        return;
                    }
                }
                sleep_until_stopped(&stop, backoff);
                backoff = backoff.saturating_mul(2).min(WATCH_RECONNECT_MAX);
                continue;
            };
            let mut seq = match client.watch(None, Duration::ZERO) {
                Ok(WatchEvent::Changed(seq) | WatchEvent::Timeout(seq)) => {
                    backoff = WATCH_RECONNECT_INITIAL;
                    seq
                }
                Err(_) => {
                    if connected {
                        connected = false;
                        if ui_tx.send(UiEvent::WatchState(false)).is_err() {
                            return;
                        }
                    }
                    // A live server that answers Ping but rejects Watch predates
                    // Watch support; fall back permanently to periodic refresh
                    // instead of spinning or flooding server.log.
                    if ipc::ping(&ctx).is_ok() {
                        return;
                    }
                    sleep_until_stopped(&stop, backoff);
                    backoff = backoff.saturating_mul(2).min(WATCH_RECONNECT_MAX);
                    continue;
                }
            };
            if !connected {
                connected = true;
                if ui_tx.send(UiEvent::WatchState(true)).is_err() {
                    return;
                }
                // Catch any update that happened while disconnected.
                if ui_tx.send(UiEvent::StoreChanged).is_err() {
                    return;
                }
            }
            while !stop.load(Ordering::Acquire) {
                match client.watch(Some(seq), WATCH_SLICE) {
                    Ok(WatchEvent::Changed(new_seq)) => {
                        seq = new_seq;
                        if ui_tx.send(UiEvent::StoreChanged).is_err() {
                            return;
                        }
                    }
                    Ok(WatchEvent::Timeout(cur_seq)) => {
                        seq = cur_seq;
                    }
                    Err(_) => {
                        connected = false;
                        if ui_tx.send(UiEvent::WatchState(false)).is_err() {
                            return;
                        }
                        break;
                    }
                }
            }
        }
    })
}

fn sleep_until_stopped(stop: &AtomicBool, duration: Duration) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Acquire) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

struct App {
    view: View,
    sort: Sort,
    group: Option<Sort>,
    sessions: Vec<ListedSession>,
    panes: Vec<Pane>,
    processes: process::Table,
    selected: usize,
    selected_pane: Option<Pane>,
    /// The selected pane shows the selected session's own output. False when
    /// the pane only hosts the session as a background tab.
    pane_shows_session: bool,
    selected_transcript: Option<transcript::Source>,
    transcript_reader: Box<transcript::Reader>,
    ctx: Context,
    preview: Option<String>,
    preview_pending_since: Option<Instant>,
    preview_in_flight: Option<u64>,
    preview_maximized: bool,
    /// Show tool calls and reasoning in conversation previews.
    show_details: bool,
    filter: String,
    filter_query_source: String,
    filter_query: pick::Query,
    input: Input,
    idle_enabled: bool,
    idle: Duration,
    idle_input: String,
    memo_input: String,
    memo_session: Option<ListedSession>,
    message_input: String,
    message_session: Option<ListedSession>,
    confirm_session: Option<ListedSession>,
    pending: Option<Pending>,
    git: Option<git::RepoInfo>,
    branch: Option<String>,
    git_cwd: Option<String>,
    git_pending_since: Option<Instant>,
    message: Option<String>,
    dirty: bool,
    needs_redraw: bool,
    watch_connected: bool,
    event_tx: Sender<UiEvent>,
    event_rx: Receiver<UiEvent>,
    /// Spawned fetches whose result has not been drained yet.
    in_flight: usize,
    refresh_generation: u64,
    preview_generation: u64,
    git_generation: u64,
    previews: HashMap<String, String>,
    transcript_previews: HashMap<transcript::Source, CachedTranscript>,
    gits: HashMap<String, CachedGit>,
    branches: RefCell<HashMap<String, Option<String>>>,
}

impl App {
    fn new(ctx: &Context) -> Self {
        let (event_tx, event_rx) = mpsc::channel();
        Self {
            view: View::Active,
            sort: Sort::Created,
            group: None,
            sessions: Vec::new(),
            panes: Vec::new(),
            processes: process::Table::default(),
            selected: 0,
            selected_pane: None,
            // update_selection owns this flag; tests that drive select_preview
            // directly mean the pane to show the selected session.
            pane_shows_session: true,
            selected_transcript: None,
            transcript_reader: Box::default(),
            ctx: ctx.clone(),
            preview: None,
            preview_pending_since: None,
            preview_in_flight: None,
            preview_maximized: false,
            show_details: false,
            filter: String::new(),
            filter_query_source: String::new(),
            filter_query: pick::Query::default(),
            input: Input::Normal,
            idle_enabled: false,
            idle: DEFAULT_IDLE,
            idle_input: String::new(),
            memo_input: String::new(),
            memo_session: None,
            message_input: String::new(),
            message_session: None,
            confirm_session: None,
            pending: None,
            git: None,
            branch: None,
            git_cwd: None,
            git_pending_since: None,
            message: None,
            dirty: false,
            needs_redraw: true,
            watch_connected: false,
            event_tx,
            event_rx,
            in_flight: 0,
            refresh_generation: 0,
            preview_generation: 0,
            git_generation: 0,
            previews: HashMap::new(),
            transcript_previews: HashMap::new(),
            gits: HashMap::new(),
            branches: RefCell::new(HashMap::new()),
        }
    }

    fn sync_filter_query(&mut self) {
        self.filter_query_source.clone_from(&self.filter);
        self.filter_query = pick::Query::from_str(&self.filter);
    }

    fn branch_matches(&self, cwd: &str, pred: &mut dyn FnMut(&str) -> bool) -> bool {
        if let Some(cached) = self.branches.borrow().get(cwd) {
            return cached.as_deref().is_some_and(pred);
        }
        if let Some(cached) = self.gits.get(cwd) {
            return cached.branch.as_deref().is_some_and(pred);
        }
        let branch = git::branch(Path::new(cwd));
        let matched = branch.as_deref().is_some_and(pred);
        self.branches.borrow_mut().insert(cwd.to_string(), branch);
        matched
    }

    fn filtered(&self) -> Vec<&ListedSession> {
        if self.filter.is_empty() {
            return self.sessions.iter().collect();
        }
        let adhoc;
        let query = if self.filter_query_source == self.filter {
            &self.filter_query
        } else {
            adhoc = pick::Query::from_str(&self.filter);
            &adhoc
        };
        if query.is_empty() {
            return self.sessions.iter().collect();
        }
        self.sessions
            .iter()
            .filter(|session| {
                query.matches_with(session, |cwd, pred| self.branch_matches(cwd, pred))
            })
            .collect()
    }

    fn selected_session(&self) -> Option<&ListedSession> {
        self.filtered().get(self.selected).copied()
    }

    fn spawn(&mut self, fetch: Fetch) {
        self.in_flight += 1;
        spawn_fetch(&self.event_tx, fetch);
    }

    fn refresh(&mut self) {
        self.refresh_generation += 1;
        let (resumable, idle) = match self.view {
            View::Active => (false, None),
            View::Resumable => (true, self.idle_enabled.then_some(self.idle)),
        };
        self.spawn(Fetch::Refresh(Box::new(RefreshRequest {
            ctx: self.ctx.clone(),
            resumable,
            idle,
            generation: self.refresh_generation,
        })));
    }

    fn apply_non_terminal_event(&mut self, event: UiEvent) -> Option<io::Result<Event>> {
        match event {
            UiEvent::Terminal(ev) => Some(ev),
            UiEvent::Fetched(fetched) => {
                self.in_flight = self.in_flight.saturating_sub(1);
                self.handle_fetched(fetched);
                None
            }
            UiEvent::StoreChanged => {
                self.dirty = true;
                None
            }
            UiEvent::WatchState(connected) => {
                self.watch_connected = connected;
                None
            }
        }
    }

    /// How long the UI loop may block waiting on `event_rx`: until the earliest
    /// pending debounce, live preview, local liveness, or housekeeping refresh
    /// deadline. Background fetches wake `event_rx` directly, so `in_flight`
    /// never forces short polling, and an overdue preview mark while a preview
    /// fetch is already in flight is omitted so the loop never spins at zero.
    fn next_timeout(
        &self,
        now: Instant,
        next_refresh: Option<Instant>,
        next_live_preview: Option<Instant>,
        next_liveness: Option<Instant>,
    ) -> Option<Duration> {
        let preview_deadline = self
            .preview_in_flight
            .is_none()
            .then_some(self.preview_pending_since)
            .flatten()
            .map(|since| since + PREVIEW_DEBOUNCE);
        let deadline = [
            preview_deadline,
            self.git_pending_since.map(|since| since + PREVIEW_DEBOUNCE),
            next_refresh,
            next_live_preview,
            next_liveness,
        ]
        .into_iter()
        .flatten()
        .min()?;
        Some(deadline.saturating_duration_since(now))
    }

    fn needs_live_preview_tick(&self) -> bool {
        self.has_preview()
            && self
                .selected_session()
                .is_some_and(|session| session.status.is_busy())
            && self.preview_in_flight.is_none()
            && self.preview_pending_since.is_none()
    }

    /// True when the active list holds a session whose exit is not signaled
    /// through the server (non-persistent CLI hook or non-persistent plugin),
    /// so the UI should run a cheap local `is_active` check every second.
    fn needs_local_liveness_check(&self) -> bool {
        self.view == View::Active
            && self.sessions.iter().any(|session| {
                !session.connected
                    && !(session.kind == SessionKind::Hook && session.source == Source::Desktop)
                    && (session.pid.is_some() || session.kind == SessionKind::Plugin)
            })
    }

    fn has_inactive_session(&self, now_ms: u64) -> bool {
        self.view == View::Active
            && self
                .sessions
                .iter()
                .any(|session| !session.is_active(now_ms))
    }

    fn handle_fetched(&mut self, fetched: Fetched) {
        match fetched {
            Fetched::Focus(result) => {
                self.message = Some(match result {
                    Ok(()) => "sent focus request".into(),
                    Err(err) => format!("focus: {err:#}"),
                });
                self.needs_redraw = true;
            }
            Fetched::Send { label, result } => {
                self.message = Some(match result {
                    Ok(()) => format!("sent to {label}"),
                    Err(err) => format!("send: {err:#}"),
                });
                self.needs_redraw = true;
            }
            Fetched::Transcript {
                source,
                reader,
                content,
                details,
                generation,
            } => {
                // A style change makes an older result stale, but its reader
                // still holds the stream or log position to continue from.
                if details != self.show_details {
                    if self.selected_transcript.as_ref() == Some(&source) {
                        self.transcript_reader = reader;
                    }
                    if self.preview_in_flight == Some(generation) {
                        self.preview_in_flight = None;
                    }
                    return;
                }
                // A fetch finishing after navigation can still warm the cache,
                // but must not replace a newer result for the same source.
                if self
                    .transcript_previews
                    .get(&source)
                    .is_none_or(|cached| generation > cached.generation)
                {
                    if self.transcript_previews.len() >= CACHE_CAP
                        && !self.transcript_previews.contains_key(&source)
                    {
                        self.transcript_previews.clear();
                    }
                    self.transcript_previews.insert(
                        source.clone(),
                        CachedTranscript {
                            generation,
                            details,
                            content: content.clone(),
                        },
                    );
                }
                if self.preview_in_flight != Some(generation) {
                    return;
                }
                self.preview_in_flight = None;
                if self.selected_transcript.as_ref() == Some(&source) {
                    self.transcript_reader = reader;
                    if self.preview.as_ref() != Some(&content) {
                        self.preview = Some(content);
                        self.needs_redraw = true;
                    }
                }
            }
            Fetched::Refresh { generation, result } => {
                if generation != self.refresh_generation {
                    return;
                }
                match result {
                    Ok(refreshed) => self.apply_refresh(refreshed),
                    Err(err) => {
                        self.message = Some(format!("{err:#}"));
                        self.needs_redraw = true;
                    }
                }
            }
            Fetched::Preview {
                generation,
                pane_id,
                content,
            } => {
                if self.preview_in_flight != Some(generation) {
                    return;
                }
                self.preview_in_flight = None;
                let Some(content) = content else {
                    return;
                };
                if self.previews.get(&pane_id) != Some(&content) {
                    if self.previews.len() >= CACHE_CAP && !self.previews.contains_key(&pane_id) {
                        self.previews.clear();
                    }
                    self.previews.insert(pane_id.clone(), content.clone());
                }
                if self
                    .selected_pane
                    .as_ref()
                    .is_some_and(|pane| pane.id == pane_id)
                    && self.pane_shows_session
                    && self.preview.as_ref() != Some(&content)
                {
                    self.preview = Some(content);
                    self.needs_redraw = true;
                }
            }
            Fetched::Git {
                generation,
                cwd,
                branch,
                info,
            } => {
                if self.gits.len() >= CACHE_CAP {
                    self.gits.clear();
                }
                self.gits.insert(
                    cwd.clone(),
                    CachedGit {
                        branch: branch.clone(),
                        info: info.clone(),
                    },
                );
                self.branches
                    .borrow_mut()
                    .insert(cwd.clone(), branch.clone());
                if generation != self.git_generation {
                    return;
                }
                if self.git_cwd.as_deref() == Some(cwd.as_str()) {
                    self.branch = branch;
                    self.git = info;
                    self.needs_redraw = true;
                }
            }
        }
    }

    fn apply_refresh(&mut self, refreshed: Refreshed) {
        let keep = self
            .selected_session()
            .map(|session| (session.provider.clone(), session.session_id.clone()));
        self.needs_redraw = true;
        self.panes = refreshed.panes;
        self.processes = refreshed.processes;
        self.sessions = refreshed.sessions;
        *self.branches.borrow_mut() = refreshed.branches;
        sort_sessions(
            &mut self.sessions,
            self.sort,
            self.group,
            self.ctx.label_roots(),
        );
        self.restore_selection(keep);
        if self.has_preview() && self.preview_in_flight.is_none() {
            self.preview_pending_since.get_or_insert_with(Instant::now);
        }
        // Refresh git status immediately so the details stay live.
        if self.git_cwd.is_some() {
            self.git_pending_since.get_or_insert_with(Instant::now);
        }
        self.request_git();
    }

    // Follow the previously selected session across reorders; fall back to
    // clamping the index when it is gone.
    fn restore_selection(&mut self, keep: Option<(String, String)>) {
        if let Some((provider, session_id)) = keep
            && let Some(pos) = self.filtered().iter().position(|session| {
                session.provider == provider && session.session_id == session_id
            })
        {
            self.selected = pos;
        }
        self.clamp_selection();
        self.update_selection();
    }

    fn clamp_selection(&mut self) {
        let len = self.filtered().len();
        self.selected = self.selected.min(len.saturating_sub(1));
    }

    fn update_selection(&mut self) {
        let (resolved, preview) = match self.selected_session() {
            Some(session) => {
                let resolved =
                    resolve_session_pane(&self.panes, session, std::process::id(), &self.processes)
                        .map(|resolved| (resolved.pane.clone(), resolved.own_content));
                let (pane, own_content) = resolved.clone().unzip();
                let hub = hubs::located(session, pane, own_content.unwrap_or(false));
                let preview = providers::preview(&self.ctx, hub.as_ref(), session);
                (resolved, preview)
            }
            None => (None, None),
        };
        self.pane_shows_session = matches!(preview, Some(Preview::Pane(_)));
        self.select_preview(resolved.map(|(pane, _)| pane));
        let transcript = match preview {
            Some(Preview::Log(source)) => Some(source),
            _ => None,
        };
        if transcript != self.selected_transcript {
            self.selected_transcript = transcript;
            *self.transcript_reader = Default::default();
            // Invalidate any transcript or pane fetch from the old selection.
            self.preview_in_flight = None;
            self.preview_pending_since = self.has_preview().then(Instant::now);
            self.preview = self
                .selected_transcript
                .as_ref()
                .and_then(|source| {
                    self.transcript_previews
                        .get(source)
                        .filter(|cached| cached.details == self.show_details)
                        .map(|cached| cached.content.clone())
                })
                .or_else(|| {
                    self.selected_pane
                        .as_ref()
                        .filter(|_| self.pane_shows_session)
                        .and_then(|pane| self.previews.get(&pane.id).cloned())
                });
            self.needs_redraw = true;
        }
        let cwd = self
            .selected_session()
            .and_then(|session| session.cwd.clone())
            .filter(|cwd| !cwd.is_empty());
        if cwd != self.git_cwd {
            self.git_cwd = cwd;
            let cached = self.git_cwd.as_ref().and_then(|cwd| self.gits.get(cwd));
            self.branch = cached.and_then(|cached| cached.branch.clone());
            self.git = cached.and_then(|cached| cached.info.clone());
            self.git_pending_since = Some(Instant::now());
        }
    }

    fn has_preview(&self) -> bool {
        self.pane_shows_session && self.selected_pane.is_some()
            || self.selected_transcript.is_some()
    }

    fn select_preview(&mut self, pane: Option<Pane>) {
        if pane != self.selected_pane {
            self.needs_redraw = true;
        }
        // A selected transcript owns the preview content; overwriting it with
        // the (irrelevant) pane cache would flash "Loading" on every refresh
        // until the next transcript fetch returns.
        if self.selected_transcript.is_none() {
            let new_preview = pane
                .as_ref()
                .filter(|_| self.pane_shows_session)
                .and_then(|pane| self.previews.get(&pane.id).cloned());
            if new_preview != self.preview {
                self.preview = new_preview;
                self.needs_redraw = true;
            }
        }
        if pane.as_ref().map(|pane| &pane.id) != self.selected_pane.as_ref().map(|pane| &pane.id) {
            self.preview_pending_since = pane.as_ref().map(|_| Instant::now());
        }
        self.selected_pane = pane;
    }

    fn next_preview_fetch(&mut self, now: Instant) -> Option<Fetch> {
        if self.preview_in_flight.is_some()
            || self
                .preview_pending_since
                .is_none_or(|since| now.duration_since(since) < PREVIEW_DEBOUNCE)
        {
            return None;
        }
        self.preview_pending_since = None;
        if !self.has_preview() {
            return None;
        }
        self.preview_generation += 1;
        self.preview_in_flight = Some(self.preview_generation);
        if let Some(source) = &self.selected_transcript {
            return Some(Fetch::Transcript {
                source: source.clone(),
                reader: std::mem::take(&mut self.transcript_reader),
                details: self.show_details,
                generation: self.preview_generation,
            });
        }
        Some(Fetch::Preview {
            pane_id: self.selected_pane.as_ref()?.id.clone(),
            generation: self.preview_generation,
        })
    }

    fn request_preview(&mut self) {
        if let Some(fetch) = self.next_preview_fetch(Instant::now()) {
            self.spawn(fetch);
        }
    }

    fn request_git(&mut self) {
        if self.git_pending_since.take().is_none() {
            return;
        }
        let Some(cwd) = self.git_cwd.clone() else {
            self.git = None;
            self.branch = None;
            return;
        };
        self.git_generation += 1;
        self.spawn(Fetch::Git {
            cwd,
            generation: self.git_generation,
        });
    }

    fn move_by(&mut self, delta: i32) {
        let len = self.filtered().len() as i32;
        if len == 0 {
            return;
        }
        self.selected = (self.selected as i32 + delta).clamp(0, len - 1) as usize;
        self.update_selection();
    }

    fn set_view(&mut self, view: View) {
        if self.view == view {
            return;
        }
        self.view = view;
        self.selected = 0;
        self.dirty = true;
    }

    fn set_sort(&mut self, sort: Sort) {
        self.sort = sort;
        self.resort();
    }

    fn set_group(&mut self, group: Option<Sort>) {
        self.group = group;
        self.resort();
    }

    fn resort(&mut self) {
        let keep = self
            .selected_session()
            .map(|session| (session.provider.clone(), session.session_id.clone()));
        sort_sessions(
            &mut self.sessions,
            self.sort,
            self.group,
            self.ctx.label_roots(),
        );
        self.restore_selection(keep);
    }

    fn handle_key(&mut self, key: KeyEvent) -> Effect {
        if key.kind != KeyEventKind::Press {
            return Effect::None;
        }
        self.needs_redraw = true;
        self.message = None;
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Effect::Quit;
        }
        match self.input {
            Input::Filter => return self.handle_filter_key(key),
            Input::Idle => return self.handle_idle_key(key),
            Input::Memo => return self.handle_memo_key(key),
            Input::Message => return self.handle_message_key(key),
            Input::Confirm => return self.handle_confirm_key(key),
            Input::Help => {
                self.input = Input::Normal;
                return Effect::None;
            }
            Input::Normal => {}
        }
        if let Some(pending) = self.pending.take() {
            match (pending, key.code) {
                (Pending::G, KeyCode::Char('a')) => self.set_view(View::Active),
                (Pending::G, KeyCode::Char('r')) => self.set_view(View::Resumable),
                (Pending::S, KeyCode::Char('t')) => self.set_sort(Sort::Created),
                (Pending::S, KeyCode::Char('r')) => self.set_sort(Sort::Activity),
                (Pending::S, KeyCode::Char('a')) => self.set_sort(Sort::Provider),
                (Pending::S, KeyCode::Char('s')) => self.set_sort(Sort::Status),
                (Pending::S, KeyCode::Char('d')) => self.set_sort(Sort::Directory),
                (Pending::W, KeyCode::Char('t')) => self.set_group(Some(Sort::Created)),
                (Pending::W, KeyCode::Char('r')) => self.set_group(Some(Sort::Activity)),
                (Pending::W, KeyCode::Char('a')) => self.set_group(Some(Sort::Provider)),
                (Pending::W, KeyCode::Char('s')) => self.set_group(Some(Sort::Status)),
                (Pending::W, KeyCode::Char('d')) => self.set_group(Some(Sort::Directory)),
                (Pending::W, KeyCode::Char('n')) => self.set_group(None),
                (Pending::Space, KeyCode::Char('g')) => self.pending = Some(Pending::SpaceG),
                (Pending::SpaceG, KeyCode::Char('g')) => return self.open_lazygit(),
                (Pending::B, KeyCode::Char('r')) => return self.browse_selected(Browse::Repo),
                (Pending::B, KeyCode::Char('p')) => return self.browse_selected(Browse::Pr),
                _ => {}
            }
            return Effect::None;
        }
        match key.code {
            KeyCode::Char('q') => Effect::Quit,
            KeyCode::Esc => {
                if self.filter.is_empty() {
                    Effect::Quit
                } else {
                    self.filter.clear();
                    self.sync_filter_query();
                    self.clamp_selection();
                    self.update_selection();
                    Effect::None
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.move_by(1);
                Effect::None
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.move_by(-1);
                Effect::None
            }
            KeyCode::Char('g') => {
                self.pending = Some(Pending::G);
                Effect::None
            }
            KeyCode::Char('s') => {
                self.pending = Some(Pending::S);
                Effect::None
            }
            KeyCode::Char('w') => {
                self.pending = Some(Pending::W);
                Effect::None
            }
            KeyCode::Char(' ') => {
                self.pending = Some(Pending::Space);
                Effect::None
            }
            KeyCode::Char('b') => {
                self.pending = Some(Pending::B);
                Effect::None
            }
            KeyCode::Char('/') => {
                self.input = Input::Filter;
                Effect::None
            }
            KeyCode::Char('I') => {
                self.toggle_idle();
                Effect::None
            }
            KeyCode::Char('t') => {
                self.toggle_details();
                Effect::None
            }
            KeyCode::Char('=') => {
                self.toggle_maximized();
                Effect::None
            }
            KeyCode::Char('a') => self.attach_selected(),
            KeyCode::Char('r') => self.resume_selected(),
            KeyCode::Char('d') => self.confirm_remove(),
            KeyCode::Char('m') => self.edit_memo(),
            KeyCode::Char('M') => self.compose_message(),
            KeyCode::Char('?') => {
                self.input = Input::Help;
                Effect::None
            }
            _ => Effect::None,
        }
    }

    fn handle_filter_key(&mut self, key: KeyEvent) -> Effect {
        match key.code {
            KeyCode::Enter => self.input = Input::Normal,
            KeyCode::Esc => {
                self.filter.clear();
                self.sync_filter_query();
                self.input = Input::Normal;
                self.selected = 0;
                self.update_selection();
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.sync_filter_query();
                self.selected = 0;
                self.update_selection();
            }
            KeyCode::Char(ch) => {
                self.filter.push(ch);
                self.sync_filter_query();
                self.selected = 0;
                self.update_selection();
            }
            KeyCode::Up => self.move_by(-1),
            KeyCode::Down => self.move_by(1),
            _ => {}
        }
        Effect::None
    }

    fn handle_idle_key(&mut self, key: KeyEvent) -> Effect {
        match key.code {
            KeyCode::Enter => match parse_duration(&self.idle_input) {
                Ok(idle) => {
                    self.idle = idle;
                    self.idle_enabled = true;
                    self.input = Input::Normal;
                    self.dirty = true;
                }
                Err(err) => self.message = Some(format!("{err:#}")),
            },
            KeyCode::Esc => self.input = Input::Normal,
            KeyCode::Backspace => {
                self.idle_input.pop();
            }
            KeyCode::Char(ch) => self.idle_input.push(ch),
            _ => {}
        }
        Effect::None
    }

    fn handle_memo_key(&mut self, key: KeyEvent) -> Effect {
        match key.code {
            KeyCode::Enter => {
                self.input = Input::Normal;
                return match self.memo_session.take() {
                    Some(session) => Effect::Memo(session, std::mem::take(&mut self.memo_input)),
                    None => Effect::None,
                };
            }
            KeyCode::Esc => {
                self.input = Input::Normal;
                self.memo_session = None;
                self.memo_input.clear();
            }
            KeyCode::Backspace => {
                self.memo_input.pop();
            }
            KeyCode::Char(ch) => self.memo_input.push(ch),
            _ => {}
        }
        Effect::None
    }

    fn handle_message_key(&mut self, key: KeyEvent) -> Effect {
        match key.code {
            KeyCode::Enter => {
                if self.message_input.trim().is_empty() {
                    self.message = Some("message is empty".into());
                    return Effect::None;
                }
                self.input = Input::Normal;
                return match self.message_session.take() {
                    Some(session) => Effect::Send(session, std::mem::take(&mut self.message_input)),
                    None => Effect::None,
                };
            }
            KeyCode::Esc => {
                self.input = Input::Normal;
                self.message_session = None;
                self.message_input.clear();
            }
            KeyCode::Backspace => {
                self.message_input.pop();
            }
            KeyCode::Char(ch) => self.message_input.push(ch),
            _ => {}
        }
        Effect::None
    }

    fn handle_confirm_key(&mut self, key: KeyEvent) -> Effect {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                self.input = Input::Normal;
                match self.confirm_session.take() {
                    Some(session) => Effect::Remove(session),
                    None => Effect::None,
                }
            }
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                self.input = Input::Normal;
                self.confirm_session = None;
                Effect::None
            }
            _ => Effect::None,
        }
    }

    fn toggle_idle(&mut self) {
        if self.view != View::Resumable {
            self.message = Some("idle filter applies to the resumable list (gr)".into());
            return;
        }
        if self.idle_enabled {
            self.idle_enabled = false;
            self.dirty = true;
        } else {
            self.idle_input = format_duration(self.idle);
            self.input = Input::Idle;
        }
    }

    fn toggle_maximized(&mut self) {
        if !self.has_preview() {
            self.message = Some("no preview for the selected session".into());
            return;
        }
        self.preview_maximized = !self.preview_maximized;
    }

    fn toggle_details(&mut self) {
        self.show_details = !self.show_details;
        self.transcript_previews.clear();
        if self.selected_transcript.is_some() {
            let style = transcript::Style::conversation(self.show_details);
            self.preview = self.transcript_reader.render_cached(style);
            self.preview_pending_since = Some(Instant::now());
        }
        self.message = Some(if self.show_details {
            "showing tool and thinking details".into()
        } else {
            "hiding tool and thinking details".into()
        });
    }

    fn attach_selected(&mut self) -> Effect {
        let Some(session) = self.selected_session().cloned() else {
            return Effect::None;
        };
        let hub = hubs::located(
            &session,
            self.selected_pane.clone(),
            self.pane_shows_session,
        );
        Effect::Focus {
            session: Box::new(session),
            hub,
        }
    }

    fn resume_selected(&mut self) -> Effect {
        if self.view != View::Resumable {
            self.message = Some("press gr to open resumable sessions".into());
            return Effect::None;
        }
        match self.selected_session().cloned() {
            Some(session) => Effect::Resume(session),
            None => {
                self.message = Some("no session selected".into());
                Effect::None
            }
        }
    }

    fn confirm_remove(&mut self) -> Effect {
        match self.selected_session().cloned() {
            Some(session) => {
                self.confirm_session = Some(session);
                self.input = Input::Confirm;
            }
            None => self.message = Some("no session selected".into()),
        }
        Effect::None
    }

    fn edit_memo(&mut self) -> Effect {
        match self.selected_session().cloned() {
            Some(session) => {
                self.memo_input = session.memo.clone().unwrap_or_default();
                self.memo_session = Some(session);
                self.input = Input::Memo;
            }
            None => self.message = Some("no session selected".into()),
        }
        Effect::None
    }

    fn compose_message(&mut self) -> Effect {
        if self.view != View::Active {
            self.message = Some("press ga to return to active sessions".into());
            return Effect::None;
        }
        match self.selected_session().cloned() {
            Some(session) if session.status == AgentStatus::Waiting => {
                self.message = Some(format!(
                    "{} {} is waiting on a permission prompt or a question; answer it with a",
                    session.provider, session.session_id
                ));
            }
            Some(session) => {
                self.message_input.clear();
                self.message_session = Some(session);
                self.input = Input::Message;
            }
            None => self.message = Some("no session selected".into()),
        }
        Effect::None
    }

    fn open_lazygit(&mut self) -> Effect {
        match self.selected_cwd() {
            Some(cwd) => Effect::Lazygit(cwd),
            None => {
                self.message = Some("session has no working directory".into());
                Effect::None
            }
        }
    }

    fn browse_selected(&mut self, target: Browse) -> Effect {
        match self.selected_cwd() {
            Some(cwd) => Effect::Browse(cwd, target),
            None => {
                self.message = Some("session has no working directory".into());
                Effect::None
            }
        }
    }

    fn selected_cwd(&self) -> Option<PathBuf> {
        self.selected_session()
            .and_then(|session| session.cwd.clone())
            .filter(|cwd| !cwd.is_empty())
            .map(PathBuf::from)
    }
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("enable raw mode")?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen).context("enter alternate screen")?;
        let terminal = Terminal::new(CrosstermBackend::new(stdout)).context("init terminal")?;
        Ok(Self { terminal })
    }

    fn suspend(&mut self) -> Result<()> {
        disable_raw_mode().context("disable raw mode")?;
        execute!(self.terminal.backend_mut(), LeaveAlternateScreen)
            .context("leave alternate screen")?;
        Ok(())
    }

    fn resume(&mut self) -> Result<()> {
        enable_raw_mode().context("enable raw mode")?;
        execute!(self.terminal.backend_mut(), EnterAlternateScreen)
            .context("enter alternate screen")?;
        self.terminal.clear().context("clear terminal")?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
    }
}

pub fn run_tmux(ctx: &Context) -> Result<()> {
    if !tmux::available() {
        bail!("tmux is required for --tmux");
    }
    let name = ctx
        .berth_bin
        .file_stem()
        .and_then(|name| name.to_str())
        .context("invalid agent-berth binary path")?;
    let me = std::process::id();
    // Without a running tmux server there are no panes; the spawn below
    // creates the session.
    let panes = tmux::list_panes(true).unwrap_or_default();
    let processes = process::Table::default();
    if let Some(pane) = panes
        .iter()
        .find(|pane| processes.tree_contains_named(pane.pid, name, me))
    {
        return tmux::attach_pane(pane);
    }
    let cwd = std::env::current_dir().context("current directory")?;
    let cmd = vec![ctx.berth_bin.display().to_string(), "tui".into()];
    let pane_id = tmux::spawn_window_default("berth", &cwd, &cmd)?;
    let pane = tmux::find_pane(&pane_id)?.context("new TUI window not found")?;
    tmux::attach_pane(&pane)
}

pub fn run(ctx: &Context) -> Result<()> {
    let mut guard = TerminalGuard::enter()?;
    let mut app = App::new(ctx);
    let stop_watch = Arc::new(AtomicBool::new(false));
    let _watch_thread =
        spawn_watch_subscriber(ctx.clone(), app.event_tx.clone(), stop_watch.clone());
    let mut terminal_reader = TerminalReader::spawn(app.event_tx.clone());
    app.refresh();
    let mut last_refresh = Instant::now();
    let mut last_live_preview = Instant::now();
    let mut last_liveness_check = Instant::now();
    loop {
        let refresh_interval = if app.watch_connected {
            IDLE_REFRESH
        } else {
            REFRESH
        };
        if last_refresh.elapsed() >= refresh_interval {
            app.refresh();
            last_refresh = Instant::now();
            last_liveness_check = last_refresh;
        } else if app.watch_connected
            && app.needs_local_liveness_check()
            && last_liveness_check.elapsed() >= LIVENESS_CHECK
        {
            last_liveness_check = Instant::now();
            if app.has_inactive_session(crate::store::now_ms()) {
                app.refresh();
                last_refresh = last_liveness_check;
            }
        }
        if app.needs_live_preview_tick() && last_live_preview.elapsed() >= REFRESH {
            app.preview_pending_since = Some(Instant::now());
            last_live_preview = Instant::now();
        }
        app.request_preview();
        if app
            .git_pending_since
            .is_some_and(|since| since.elapsed() >= PREVIEW_DEBOUNCE)
        {
            app.request_git();
        }
        if app.needs_redraw {
            guard.terminal.draw(|frame| render(frame, &app))?;
            app.needs_redraw = false;
        }

        let now = Instant::now();
        let next_refresh = Some(last_refresh + refresh_interval);
        let next_live_preview = app
            .needs_live_preview_tick()
            .then_some(last_live_preview + REFRESH);
        let next_liveness = (app.watch_connected && app.needs_local_liveness_check())
            .then_some(last_liveness_check + LIVENESS_CHECK);
        let first = match app.next_timeout(now, next_refresh, next_live_preview, next_liveness) {
            Some(timeout) => match app.event_rx.recv_timeout(timeout) {
                Ok(ev) => Some(ev),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match app.event_rx.recv() {
                Ok(ev) => Some(ev),
                Err(_) => break,
            },
        };

        let mut pending_terminal = first.and_then(|ev| app.apply_non_terminal_event(ev));
        while let Ok(ev) = app.event_rx.try_recv() {
            if let Some(term) = app.apply_non_terminal_event(ev) {
                pending_terminal = Some(term);
            }
        }

        if let Some(term_res) = pending_terminal {
            terminal_reader.note_received();
            let ev = term_res.context("read terminal event")?;
            let quit = match ev {
                Event::Key(key) => match app.handle_key(key) {
                    Effect::None => false,
                    Effect::Quit => true,
                    Effect::Focus { session, hub } if hub.focus_in_foreground(&session) => {
                        let keeps_terminal = hub.focus_keeps_terminal();
                        attach_effect(&mut guard, &mut app, keeps_terminal, || {
                            providers::focus(ctx, hub.as_ref(), &session)
                        });
                        false
                    }
                    Effect::Focus { session, hub } => {
                        app.spawn(Fetch::Focus {
                            ctx: Box::new(ctx.clone()),
                            session,
                            hub,
                        });
                        false
                    }
                    Effect::Resume(session) => {
                        match resume_session(ctx, &session) {
                            Ok(pane) => {
                                let keeps_terminal =
                                    pane.host == Host::Tmux && tmux::should_switch();
                                attach_effect(&mut guard, &mut app, keeps_terminal, || {
                                    host::attach(&pane)
                                })
                            }
                            Err(err) => app.message = Some(format!("{err:#}")),
                        }
                        false
                    }
                    Effect::Remove(session) => {
                        remove_effect(&mut app, ctx, &session);
                        false
                    }
                    Effect::Memo(session, memo) => {
                        memo_effect(&mut app, ctx, &session, &memo);
                        false
                    }
                    Effect::Send(session, message) => {
                        app.spawn(Fetch::Send {
                            session: Box::new(session),
                            message,
                        });
                        false
                    }
                    Effect::Lazygit(cwd) => {
                        lazygit_effect(&mut guard, &mut app, &cwd);
                        false
                    }
                    Effect::Browse(cwd, target) => {
                        browse_effect(&mut app, &cwd, target);
                        false
                    }
                },
                Event::Resize(..) => {
                    app.needs_redraw = true;
                    false
                }
                _ => false,
            };
            if quit {
                break;
            }
            terminal_reader.resume_reading();
        }

        if app.dirty {
            app.refresh();
            app.dirty = false;
            last_refresh = Instant::now();
        }
    }
    stop_watch.store(true, Ordering::Release);
    terminal_reader.shutdown();
    Ok(())
}

/// Runs `attach`, releasing the terminal to it unless focusing only
/// switches an attached client and keeps this terminal free.
fn attach_effect(
    guard: &mut TerminalGuard,
    app: &mut App,
    keeps_terminal: bool,
    attach: impl FnOnce() -> Result<()>,
) {
    let result = if keeps_terminal {
        attach()
    } else {
        let _ = guard.suspend();
        let result = attach();
        let resumed = guard.resume();
        result.and(resumed)
    };
    if let Err(err) = result {
        app.message = Some(format!("attach: {err:#}"));
    }
    app.dirty = true;
}

fn lazygit_effect(guard: &mut TerminalGuard, app: &mut App, cwd: &Path) {
    let _ = guard.suspend();
    let result = std::process::Command::new("lazygit")
        .current_dir(cwd)
        .status()
        .context("run lazygit")
        .and_then(|status| {
            if status.success() {
                Ok(())
            } else {
                bail!("lazygit exited with {status}");
            }
        });
    let resumed = guard.resume();
    if let Err(err) = result.and(resumed) {
        app.message = Some(format!("{err:#}"));
    }
    app.dirty = true;
}

fn browse_effect(app: &mut App, cwd: &Path, target: Browse) {
    let args = match target {
        Browse::Repo => ["repo", "view", "-w"],
        Browse::Pr => ["pr", "view", "-w"],
    };
    match std::process::Command::new("gh")
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            app.message = Some(if detail.is_empty() {
                format!("gh {} {} failed", args[0], args[1])
            } else {
                format!("gh: {detail}")
            });
        }
        Err(err) => app.message = Some(format!("gh: {err:#}")),
    }
}

fn resume_session(ctx: &Context, session: &ListedSession) -> Result<Pane> {
    if session.source == Source::Desktop {
        bail!("desktop sessions cannot be resumed");
    }
    let cwd = session
        .cwd
        .clone()
        .filter(|cwd| !cwd.is_empty())
        .context("session has no working directory")?;
    let cwd = PathBuf::from(cwd);
    let window = resume::window_name(session);
    let pane_id = match host::for_spawn()? {
        Host::Tmux => {
            if !tmux::available() {
                bail!("tmux is required to resume CLI sessions");
            }
            let name = tmux::ensure_session(&cwd)?;
            tmux::spawn_window(&name, &window, &cwd, &session.cmdline, &[])?
        }
        Host::Herdr => {
            if !crate::herdr::available() {
                bail!("herdr-core is required to resume CLI sessions");
            }
            crate::herdr::spawn(&window, &cwd, &session.cmdline, &[])?
        }
    };
    db::mark_resumed(ctx, &session.provider, &session.session_id)?;
    host::list_panes()
        .into_iter()
        .find(|pane| pane.id == pane_id)
        .context("resumed pane not found")
}

fn remove_effect(app: &mut App, ctx: &Context, session: &ListedSession) {
    match db::mark_removed(ctx, &session.provider, &session.session_id) {
        Ok(()) => {
            app.message = Some(format!(
                "removed {} {}",
                session.provider, session.session_id
            ));
            app.dirty = true;
        }
        Err(err) => app.message = Some(format!("remove: {err:#}")),
    }
}

fn memo_effect(app: &mut App, ctx: &Context, session: &ListedSession, memo: &str) {
    match db::set_memo(ctx, &session.provider, &session.session_id, memo) {
        Ok(()) => {
            app.message = Some(if memo.trim().is_empty() {
                format!(
                    "cleared memo for {} {}",
                    session.provider, session.session_id
                )
            } else {
                format!("memo set for {} {}", session.provider, session.session_id)
            });
            app.dirty = true;
        }
        Err(err) => app.message = Some(format!("memo: {err:#}")),
    }
}

fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();
    frame.render_widget(
        Block::default().style(Style::default().fg(latte::TEXT).bg(latte::BASE)),
        area,
    );
    if app.preview_maximized && app.has_preview() {
        render_preview(frame, app, area);
    } else {
        let rows = Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).split(area);
        let cols = Layout::horizontal([Constraint::Percentage(35), Constraint::Percentage(65)])
            .split(rows[0]);
        render_list(frame, app, cols[0]);
        if app.has_preview() {
            let right = Layout::vertical([Constraint::Percentage(40), Constraint::Percentage(60)])
                .split(cols[1]);
            render_details(frame, app, right[0]);
            render_preview(frame, app, right[1]);
        } else {
            render_details(frame, app, cols[1]);
        }
        render_footer(frame, app, rows[1]);
    }
    if app.input == Input::Help {
        render_help(frame, area);
    }
}

fn help_lines() -> Vec<Line<'static>> {
    let key_width = HELP
        .iter()
        .flat_map(|(_, rows)| rows.iter().map(|(keys, _)| keys.chars().count()))
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    for (index, (section, rows)) in HELP.iter().enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(
            *section,
            Style::default()
                .fg(latte::MAUVE)
                .add_modifier(Modifier::BOLD),
        )));
        for (keys, description) in *rows {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {keys:<key_width$}  "),
                    Style::default().fg(latte::YELLOW),
                ),
                Span::styled(*description, Style::default().fg(latte::TEXT)),
            ]));
        }
    }
    lines
}

fn render_help(frame: &mut Frame, area: Rect) {
    let lines = help_lines();
    let width = lines
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0)
        .saturating_add(2) as u16;
    let height = (lines.len() as u16).saturating_add(2);
    let popup = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width: width.min(area.width),
        height: height.min(area.height),
    };
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .title(" Keyboard shortcuts ")
                .style(Style::default().bg(latte::MANTLE)),
        ),
        popup,
    );
}

fn render_list(frame: &mut Frame, app: &App, area: Rect) {
    let sessions = app.filtered();
    let title_width = (area.width as usize)
        .saturating_sub(2 + 1 + 2 + 2 + 1)
        .max(1);
    let now = crate::store::now_ms();
    let mut items = Vec::new();
    let mut previous_group = None;
    let mut previous_repo: Option<String> = None;
    let mut previous_worktree: Option<String> = None;
    let mut selected_row = None;
    let header_budget = area.width.saturating_sub(4) as usize;
    for (index, session) in sessions.iter().enumerate() {
        if let Some(group_by) = app.group {
            let group = session_group(session, group_by, now);
            if previous_group.as_ref() != Some(&group) {
                if group_by == Sort::Directory {
                    push_directory_headers(
                        &mut items,
                        &mut previous_repo,
                        &mut previous_worktree,
                        &group,
                        app,
                        header_budget,
                    );
                } else {
                    let label = list::truncate(&group, header_budget);
                    items.push(group_header(&label, 0));
                }
                previous_group = Some(group);
            }
        }
        let selected = index == app.selected;
        if selected {
            selected_row = Some(items.len());
        }
        let title = list::truncate(session.display_title().unwrap_or("-"), title_width);
        // The highlight only paints the row background; bolding the logo glyph
        // would make terminals pick a bold fallback font for it, which draws
        // the glyph at a different offset than the regular one.
        let emphasis = if selected {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        items.push(ListItem::new(Line::from(vec![
            Span::raw(" "),
            Span::styled(logo(&session.provider), Style::default().fg(latte::MAUVE)),
            Span::raw(" "),
            Span::styled(
                session.status.as_str()[..1].to_ascii_uppercase(),
                status_style(session.status).patch(emphasis),
            ),
            Span::raw(" "),
            Span::styled(title, emphasis),
            Span::raw(" "),
        ])));
    }
    let count = sessions.len();
    let mut title = match app.view {
        View::Active => format!(" Active ({count}) "),
        View::Resumable => format!(" Resumable ({count}) "),
    };
    if app.view == View::Resumable && app.idle_enabled {
        title = format!(
            "{}· idle ≤ {} ",
            title.trim_end(),
            format_duration(app.idle)
        );
    }
    if !app.filter.is_empty() {
        title = format!("{}· /{} ", title.trim_end(), app.filter);
    }
    let mut footer = format!(" sort: {} ", app.sort.label());
    if let Some(group) = app.group {
        footer = format!("{}· group: {} ", footer, group.label());
    }
    let list_widget = List::new(items)
        .block(Block::bordered().title(title).title_bottom(footer))
        .highlight_style(Style::default().bg(latte::SURFACE0));
    let mut state = ListState::default();
    state.select(selected_row);
    frame.render_stateful_widget(list_widget, area, &mut state);
}

fn push_directory_headers(
    items: &mut Vec<ListItem<'static>>,
    previous_repo: &mut Option<String>,
    previous_worktree: &mut Option<String>,
    group: &str,
    app: &App,
    budget: usize,
) {
    let label = crate::paths::dir_label(group, app.ctx.label_roots());
    // A repo header also opens a second path with the same folder name, so
    // groups never merge just because their labels match.
    if previous_repo.as_deref() != Some(label.repo()) || label.worktree().is_none() {
        let repo = list::truncate(label.repo(), budget);
        items.push(group_header(&repo, 0));
        *previous_repo = Some(label.repo().to_string());
        *previous_worktree = None;
    }
    // Sessions of one worktree, including those in its subdirectories, share
    // a single header; same-named worktrees elsewhere stay apart.
    if let Some(worktree) = label.worktree()
        && previous_worktree.as_deref() != Some(label.root())
    {
        let name = list::truncate(worktree, budget.saturating_sub(2));
        items.push(group_header(&name, 2));
        *previous_worktree = Some(label.root().to_string());
    }
}

fn group_header(label: &str, indent: usize) -> ListItem<'static> {
    ListItem::new(format!("{}{label} ", " ".repeat(indent + 1))).style(
        Style::default()
            .fg(latte::BLUE)
            .bg(latte::MANTLE)
            .add_modifier(Modifier::BOLD),
    )
}

fn session_group(session: &ListedSession, group: Sort, now: u64) -> String {
    match group {
        Sort::Created | Sort::Activity => {
            let timestamp = if group == Sort::Created {
                session.created_ms
            } else {
                session.last_report_ms
            };
            match now.saturating_sub(timestamp) {
                0..=3_600_000 => "1h",
                3_600_001..=86_400_000 => "1d",
                86_400_001..=604_800_000 => "7d",
                _ => ">7d",
            }
            .into()
        }
        Sort::Provider => session.provider.clone(),
        Sort::Status => session.status.as_str().into(),
        Sort::Directory => session.cwd.clone().unwrap_or_else(|| "-".into()),
    }
}

fn render_details(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::bordered().title(" Details ");
    let Some(session) = app.selected_session() else {
        frame.render_widget(Paragraph::new("No session selected").block(block), area);
        return;
    };
    let cwd = session.cwd.clone().unwrap_or_else(|| "-".into());
    let branch = app
        .git
        .as_ref()
        .map(|info| info.branch.clone())
        .or_else(|| app.branch.clone())
        .unwrap_or_else(|| "-".into());
    let ago = list::ago_label(session.last_report_ms);
    let command = if session.cmdline.is_empty() {
        "-".into()
    } else {
        session.cmdline.join(" ")
    };
    let mut rows = vec![
        ("id", session.id()),
        ("provider", session.provider.clone()),
        ("session", session.session_id.clone()),
        ("status", session.status.as_str().to_string()),
        ("source", session.source.as_str().to_string()),
        (
            "pid",
            session
                .pid
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "-".into()),
        ),
        ("cwd", cwd),
        ("branch", branch),
    ];
    if let Some(repo) = app.git.as_ref().and_then(|info| info.github.as_ref()) {
        rows.push(("repo", repo.clone()));
    }
    rows.extend([
        ("title", session.title.clone().unwrap_or_else(|| "-".into())),
        ("ago", ago),
        ("command", command),
    ]);
    if let Some(memo) = &session.memo {
        rows.push(("memo", memo.clone()));
    }
    if let Some(pane) = &app.selected_pane {
        let label = match pane.host {
            Host::Tmux => "tmux",
            Host::Herdr => "herdr",
        };
        rows.push((label, pane_label(pane)));
    }
    let lines: Vec<Line> = rows
        .into_iter()
        .map(|(label, value)| {
            let mut spans = vec![Span::styled(
                format!("{label:<9}"),
                Style::default().fg(latte::SUBTEXT1),
            )];
            if label == "branch" {
                spans.extend(branch_spans(
                    &value,
                    app.git.as_ref().map(|info| &info.status),
                ));
                return Line::from(spans);
            }
            let style = match label {
                "provider" => Style::default().fg(latte::MAUVE),
                "status" => status_style(session.status),
                "cwd" | "repo" => Style::default().fg(latte::BLUE),
                "source" | "tmux" => Style::default().fg(latte::TEAL),
                "title" | "memo" => Style::default().add_modifier(Modifier::BOLD),
                _ => Style::default(),
            };
            spans.push(Span::styled(value, style));
            Line::from(spans)
        })
        .collect();
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn branch_spans(branch: &str, status: Option<&git::RepoStatus>) -> Vec<Span<'static>> {
    let mut spans = vec![Span::styled(
        branch.to_string(),
        Style::default().fg(latte::GREEN),
    )];
    let Some(status) = status else {
        return spans;
    };
    let bracket_style = Style::default()
        .fg(latte::SURFACE2)
        .add_modifier(Modifier::BOLD);
    let (tracking_symbol, tracking_color) = match status.tracking {
        Some((0, 0)) => ("≡", latte::GREEN),
        Some((_, 0)) => ("↑", latte::RED),
        Some((0, _)) => ("↓", latte::RED),
        Some(_) => ("↕", latte::RED),
        None => ("", latte::RED),
    };
    for (present, symbol, color, bold) in [
        (status.conflicted, "!", latte::RED, false),
        (status.stashed, "$", latte::RED, true),
        (status.deleted, "✘", latte::RED, true),
        (status.renamed, "»", latte::YELLOW, true),
        (status.modified, "!", latte::YELLOW, true),
        (status.staged, "+", latte::GREEN, true),
        (status.untracked, "?", latte::RED, true),
        (
            status.tracking.is_some(),
            tracking_symbol,
            tracking_color,
            true,
        ),
    ] {
        if !present {
            continue;
        }
        if spans.len() == 1 {
            spans.push(Span::styled(" [", bracket_style));
        }
        let mut style = Style::default().fg(color);
        if bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        spans.push(Span::styled(symbol, style));
    }
    if spans.len() > 1 {
        spans.push(Span::styled("]", bracket_style));
    }
    spans
}

fn pane_label(pane: &Pane) -> String {
    match pane.host {
        Host::Tmux => format!("{}:{} ({})", pane.session, pane.window_name, pane.id),
        Host::Herdr => format!("{} ({})", pane.window_name, pane.id),
    }
}

fn render_preview(frame: &mut Frame, app: &App, area: Rect) {
    // A selected transcript always provides the content, even when the
    // session's pane exists but only hosts it as a background tab.
    let title = match (&app.selected_transcript, &app.selected_pane) {
        (Some(_), _) => " Conversation · live transcript ".into(),
        (None, Some(pane)) => format!(" {} ", pane_label(pane)),
        (None, None) => " Preview ".into(),
    };
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let transcript = app.selected_transcript.is_some();
    let content = app.preview.as_deref().unwrap_or(if transcript {
        "Loading conversation…"
    } else {
        ""
    });
    let text = if transcript {
        Text::raw(content)
    } else {
        content
            .into_text()
            .unwrap_or_else(|_| Text::raw("Unable to render pane preview"))
    };
    let mut preview = Paragraph::new(text);
    if transcript {
        preview = preview.wrap(Wrap { trim: false });
    } else {
        preview = preview.style(Style::default().fg(Color::Reset).bg(Color::Reset));
    }
    let scroll = preview
        .line_count(inner.width)
        .saturating_sub(inner.height as usize)
        .min(u16::MAX as usize) as u16;
    let preview = preview.scroll((scroll, 0));
    frame.render_widget(preview, inner);
}

fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    frame.render_widget(
        Block::default().style(Style::default().fg(latte::TEXT).bg(latte::MANTLE)),
        area,
    );
    match app.input {
        Input::Filter => {
            frame.render_widget(Paragraph::new(format!("/{}", app.filter)), area);
            frame.set_cursor_position((area.x + 1 + app.filter.len() as u16, area.y));
        }
        Input::Idle => {
            let prompt = format!("idle within: {}", app.idle_input);
            frame.render_widget(Paragraph::new(prompt), area);
            frame.set_cursor_position((area.x + 13 + app.idle_input.len() as u16, area.y));
        }
        Input::Memo => {
            let prompt = format!("memo: {}", app.memo_input);
            frame.render_widget(Paragraph::new(prompt), area);
            frame.set_cursor_position((area.x + 6 + app.memo_input.len() as u16, area.y));
        }
        Input::Message => {
            let target = app
                .message_session
                .as_ref()
                .map(|session| session.id())
                .unwrap_or_default();
            let prefix = format!("message to {target}: ");
            frame.render_widget(
                Paragraph::new(format!("{prefix}{}", app.message_input)),
                area,
            );
            frame.set_cursor_position((
                area.x + prefix.len() as u16 + app.message_input.len() as u16,
                area.y,
            ));
        }
        Input::Confirm => {
            let label = match &app.confirm_session {
                Some(session) => format!("{} {}", session.provider, session.session_id),
                None => "session".into(),
            };
            frame.render_widget(
                Paragraph::new(format!("delete {label}? (y/N)"))
                    .style(Style::default().fg(latte::RED)),
                area,
            );
        }
        Input::Normal | Input::Help => {
            let text = match app.pending {
                Some(Pending::G) => "g — a active sessions · r resumable sessions".to_string(),
                Some(Pending::S) => {
                    "s — t creation · r recent activity · a agent provider · s status · d directory"
                        .to_string()
                }
                Some(Pending::W) => {
                    "w — t creation · r recent activity · a agent provider · s status · d directory · n off"
                        .to_string()
                }
                Some(Pending::Space) | Some(Pending::SpaceG) => "␣g — g open lazygit".to_string(),
                Some(Pending::B) => "b — r repo in browser · p pr in browser".to_string(),
                None => app.message.clone().unwrap_or_else(|| HINTS.into()),
            };
            frame.render_widget(Paragraph::new(text), area);
        }
    }
}

fn sort_sessions(
    sessions: &mut [ListedSession],
    sort: Sort,
    group: Option<Sort>,
    roots: LabelRoots<'_>,
) {
    sessions.sort_by(|a, b| {
        let group_order = match group {
            Some(criterion) => compare_sessions(a, b, criterion, roots),
            None => std::cmp::Ordering::Equal,
        };
        group_order
            .then_with(|| compare_sessions(a, b, sort, roots))
            .then_with(|| b.created_ms.cmp(&a.created_ms))
            .then_with(|| (&a.provider, &a.session_id).cmp(&(&b.provider, &b.session_id)))
    });
}

fn compare_sessions(
    a: &ListedSession,
    b: &ListedSession,
    criterion: Sort,
    roots: LabelRoots<'_>,
) -> std::cmp::Ordering {
    match criterion {
        Sort::Created => b.created_ms.cmp(&a.created_ms),
        Sort::Activity => b.last_report_ms.cmp(&a.last_report_ms),
        Sort::Provider => a.provider.cmp(&b.provider),
        Sort::Status => a.status.rank().cmp(&b.status.rank()),
        Sort::Directory => (
            a.cwd.is_none(),
            a.cwd
                .as_deref()
                .map(|dir| crate::paths::dir_label(dir, roots)),
            &a.cwd,
        )
            .cmp(&(
                b.cwd.is_none(),
                b.cwd
                    .as_deref()
                    .map(|dir| crate::paths::dir_label(dir, roots)),
                &b.cwd,
            )),
    }
}

fn status_style(status: AgentStatus) -> Style {
    let color = match status {
        AgentStatus::Running => latte::GREEN,
        AgentStatus::Waiting => latte::YELLOW,
        AgentStatus::Idle => latte::TEAL,
        AgentStatus::Done => latte::SUBTEXT1,
    };
    Style::default().fg(color)
}

#[cfg(test)]
#[path = "tui_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tui_bench.rs"]
mod bench;
