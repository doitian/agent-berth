use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use redb::Database;

use crate::db::{self, DbWrite};
use crate::ipc::{self, MAX_REQUEST_BYTES};
use crate::paths::Context as AppContext;
use crate::protocol::{Request, Response};
use crate::store::{Change, Store};
use crate::watcher::{self, WatchFallback, WatcherNotifier};

const MAX_CONNECTIONS: usize = 512;
const CONN_IO_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_WATCH_TIMEOUT_MS: u64 = 30_000;
const MAX_WATCH_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;
const ACCEPT_BACKOFF_INITIAL: Duration = Duration::from_millis(50);
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(1);
const ACCEPT_LOG_INTERVAL: Duration = Duration::from_secs(5);
const READ_CHUNK_BYTES: usize = 8192;

static SERVER_LOG: OnceLock<Mutex<std::fs::File>> = OnceLock::new();

fn init_log(ctx: &AppContext) {
    let path = crate::service::server_log_path(ctx);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = SERVER_LOG.set(Mutex::new(file));
    }
}

fn log(args: std::fmt::Arguments<'_>) {
    if let Some(file) = SERVER_LOG.get()
        && let Ok(mut file) = file.lock()
    {
        let _ = writeln!(file, "{args}");
    }
    if std::io::stderr().is_terminal() {
        eprintln!("{args}");
    }
}

pub fn run(ctx: &AppContext) -> Result<()> {
    init_log(ctx);
    log(format_args!(
        "agent-berth server starting (pid {})",
        std::process::id()
    ));
    let result = serve(ctx);
    if let Err(err) = &result {
        log(format_args!("server error: {err:#}"));
    }
    result
}

enum DbCmd {
    Write {
        write: DbWrite,
        conn_id: Option<u64>,
    },
    Shutdown,
}

struct PersistDone {
    conn_id: u64,
    result: Result<()>,
}

#[derive(Clone)]
pub(crate) struct DbWriterHandle {
    tx: mpsc::Sender<DbCmd>,
    dirty: Arc<AtomicBool>,
}

impl DbWriterHandle {
    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    pub(crate) fn submit_detached(&self, write: DbWrite) {
        if write.is_empty() {
            return;
        }
        let _ = self.tx.send(DbCmd::Write {
            write,
            conn_id: None,
        });
    }

    fn submit_with_reply(&self, write: DbWrite, conn_id: u64) -> bool {
        self.tx
            .send(DbCmd::Write {
                write,
                conn_id: Some(conn_id),
            })
            .is_ok()
    }
}

struct DbWriter {
    tx: mpsc::Sender<DbCmd>,
    dirty: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DbWriter {
    fn spawn(db: Arc<Database>, wake: WakeHandle) -> (Self, mpsc::Receiver<PersistDone>) {
        Self::spawn_with_committer(wake, move |write| db::commit_write(&db, write))
    }

    fn spawn_with_committer(
        wake: WakeHandle,
        mut commit: impl FnMut(&DbWrite) -> Result<()> + Send + 'static,
    ) -> (Self, mpsc::Receiver<PersistDone>) {
        let (tx, rx) = mpsc::channel::<DbCmd>();
        let (done_tx, done_rx) = mpsc::channel::<PersistDone>();
        let dirty = Arc::new(AtomicBool::new(false));
        let worker_dirty = dirty.clone();
        let thread = thread::spawn(move || {
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    DbCmd::Write { write, conn_id } => {
                        let is_full = matches!(write, DbWrite::Full(_));
                        let result = commit(&write);
                        match &result {
                            Ok(()) => {
                                if is_full {
                                    worker_dirty.store(false, Ordering::Release);
                                }
                            }
                            Err(_) => {
                                worker_dirty.store(true, Ordering::Release);
                            }
                        }
                        if let Some(conn_id) = conn_id {
                            let _ = done_tx.send(PersistDone { conn_id, result });
                            wake.wake();
                        } else if let Err(err) = result {
                            log(format_args!("persist: {err:#}"));
                        }
                    }
                    DbCmd::Shutdown => break,
                }
            }
        });
        (
            Self {
                tx,
                dirty,
                thread: Some(thread),
            },
            done_rx,
        )
    }

    fn handle(&self) -> DbWriterHandle {
        DbWriterHandle {
            tx: self.tx.clone(),
            dirty: self.dirty.clone(),
        }
    }

    fn shutdown(mut self) {
        let _ = self.tx.send(DbCmd::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnState {
    Reading,
    AwaitingPersist,
    Watching { since: u64, deadline: Instant },
    ClosingAfterWrite,
}

enum DispatchOutcome {
    Reply(Response),
    PendingPersist,
    Watch { since: u64, deadline: Instant },
}

enum FrameStatus {
    Incomplete,
    Line(String),
    TooLarge,
    InvalidUtf8,
}

fn take_next_frame(read_buf: &mut Vec<u8>) -> FrameStatus {
    if let Some(pos) = read_buf.iter().position(|&b| b == b'\n') {
        if pos + 1 > MAX_REQUEST_BYTES {
            read_buf.clear();
            return FrameStatus::TooLarge;
        }
        let line: Vec<u8> = read_buf.drain(..=pos).collect();
        return match String::from_utf8(line) {
            Ok(text) => FrameStatus::Line(text),
            Err(_) => FrameStatus::InvalidUtf8,
        };
    }
    if read_buf.len() > MAX_REQUEST_BYTES {
        read_buf.clear();
        return FrameStatus::TooLarge;
    }
    FrameStatus::Incomplete
}

fn encode_response(response: &Response) -> Vec<u8> {
    let mut out = serde_json::to_vec(response)
        .unwrap_or_else(|_| br#"{"status":"error","message":"encode response failed"}"#.to_vec());
    out.push(b'\n');
    out
}

struct AcceptBackoff {
    paused_until: Option<Instant>,
    delay: Duration,
    last_log: Option<Instant>,
}

impl Default for AcceptBackoff {
    fn default() -> Self {
        Self {
            paused_until: None,
            delay: ACCEPT_BACKOFF_INITIAL,
            last_log: None,
        }
    }
}

impl AcceptBackoff {
    fn on_error(&mut self, now: Instant) -> bool {
        self.paused_until = Some(now + self.delay);
        self.delay = self.delay.saturating_mul(2).min(ACCEPT_BACKOFF_MAX);
        let should_log = self
            .last_log
            .is_none_or(|last| now.duration_since(last) >= ACCEPT_LOG_INTERVAL);
        if should_log {
            self.last_log = Some(now);
        }
        should_log
    }

    fn on_success(&mut self) {
        self.paused_until = None;
        self.delay = ACCEPT_BACKOFF_INITIAL;
    }

    fn is_paused(&self, now: Instant) -> bool {
        self.paused_until.is_some_and(|until| now < until)
    }

    fn resume_at(&self, now: Instant) -> Option<Instant> {
        self.paused_until.filter(|&until| until > now)
    }
}

fn conn_io_deadline(
    state: ConnState,
    has_persistent: bool,
    read_buf_empty: bool,
    write_buf_empty: bool,
    last_activity: Instant,
) -> Option<Instant> {
    if !write_buf_empty {
        return Some(last_activity + CONN_IO_TIMEOUT);
    }
    match state {
        ConnState::Watching { deadline, .. } => Some(deadline),
        ConnState::AwaitingPersist => None,
        ConnState::ClosingAfterWrite => Some(last_activity + CONN_IO_TIMEOUT),
        ConnState::Reading => {
            if has_persistent && read_buf_empty {
                None
            } else {
                Some(last_activity + CONN_IO_TIMEOUT)
            }
        }
    }
}

struct ServerCore {
    ctx: AppContext,
    state: Arc<RwLock<Store>>,
    db_writer: DbWriterHandle,
    wake: WakeHandle,
    fallback: Arc<WatchFallback>,
    notifier: Option<WatcherNotifier>,
    shutdown: Arc<AtomicBool>,
    last_prune: Arc<Mutex<Instant>>,
}

impl ServerCore {
    fn current_seq(&self) -> u64 {
        self.state.read().map(|store| store.seq()).unwrap_or(0)
    }

    fn dispatch(
        &self,
        request: Request,
        conn_id: u64,
        has_persistent: &mut bool,
    ) -> DispatchOutcome {
        let lists = matches!(
            request,
            Request::List { .. } | Request::ListAll | Request::ListStored | Request::Stats
        );
        if lists {
            watcher::refresh_for_query(
                &self.ctx,
                &self.fallback,
                self.notifier.as_ref(),
                &self.state,
                &self.db_writer,
                &self.wake,
                &self.shutdown,
                &self.last_prune,
            );
        }
        match request {
            Request::Ping => DispatchOutcome::Reply(Response::ok()),
            Request::Notify {
                provider,
                payload,
                persistent,
            } => {
                let Ok(mut store) = self.state.write() else {
                    return DispatchOutcome::Reply(Response::error("store lock poisoned"));
                };
                if self.shutdown.load(Ordering::Acquire) {
                    return DispatchOutcome::Reply(Response::error("server shutting down"));
                }
                let change = match store.update(&provider, payload) {
                    Ok(change) => change,
                    Err(err) => {
                        return DispatchOutcome::Reply(Response::error(err.to_string()));
                    }
                };
                if persistent && let Change::Snapshot(ref delta) = change {
                    store.mark_connected(&delta.provider, &delta.instance, conn_id);
                    *has_persistent = true;
                }
                if change.is_hooks()
                    && let Some(notifier) = &self.notifier
                {
                    notifier.schedule_reconcile(&provider);
                }
                let dirty = self.db_writer.is_dirty();
                if !change.has_persistent_changes() && !dirty {
                    return DispatchOutcome::Reply(Response::ok());
                }
                store.heartbeat();
                let write = if dirty || watcher::maybe_prune(&mut store, &self.last_prune) {
                    DbWrite::Full(Box::new(db::snapshot_all(&store)))
                } else {
                    DbWrite::batch(db::batch_for_change(&store, &change))
                };
                if self.db_writer.submit_with_reply(write, conn_id) {
                    DispatchOutcome::PendingPersist
                } else {
                    DispatchOutcome::Reply(Response::error("server shutting down"))
                }
            }
            Request::List { resumable, idle_ms } => match self.state.read() {
                Ok(store) => {
                    let sessions = if resumable {
                        store.resumable(idle_ms.map(Duration::from_millis))
                    } else {
                        store.active()
                    };
                    DispatchOutcome::Reply(Response::sessions_at(sessions, store.seq()))
                }
                Err(_) => DispatchOutcome::Reply(Response::error("store lock poisoned")),
            },
            Request::ListAll => match self.state.read() {
                Ok(store) => {
                    DispatchOutcome::Reply(Response::sessions_at(store.listed(), store.seq()))
                }
                Err(_) => DispatchOutcome::Reply(Response::error("store lock poisoned")),
            },
            Request::ListStored => match self.state.read() {
                Ok(store) => {
                    DispatchOutcome::Reply(Response::sessions_at(store.stored(), store.seq()))
                }
                Err(_) => DispatchOutcome::Reply(Response::error("store lock poisoned")),
            },
            Request::Stats => match self.state.read() {
                Ok(store) => DispatchOutcome::Reply(Response::stats(store.stats())),
                Err(_) => DispatchOutcome::Reply(Response::error("store lock poisoned")),
            },
            Request::Watch { since, timeout_ms } => {
                let cur_seq = self.current_seq();
                match since {
                    None => DispatchOutcome::Reply(Response::watched(cur_seq, false)),
                    Some(since) if cur_seq > since => {
                        DispatchOutcome::Reply(Response::watched(cur_seq, true))
                    }
                    Some(_) if timeout_ms == Some(0) => {
                        DispatchOutcome::Reply(Response::watched(cur_seq, false))
                    }
                    Some(since) => {
                        let ms = timeout_ms
                            .unwrap_or(DEFAULT_WATCH_TIMEOUT_MS)
                            .min(MAX_WATCH_TIMEOUT_MS);
                        DispatchOutcome::Watch {
                            since,
                            deadline: Instant::now() + Duration::from_millis(ms),
                        }
                    }
                }
            }
            Request::Remove {
                provider,
                session_id,
                manual,
            } => {
                let Ok(mut store) = self.state.write() else {
                    return DispatchOutcome::Reply(Response::error("store lock poisoned"));
                };
                if self.shutdown.load(Ordering::Acquire) {
                    return DispatchOutcome::Reply(Response::error("server shutting down"));
                }
                let removed_at = if manual {
                    store.mark_removed(&provider, &session_id)
                } else {
                    store.mark_resumed(&provider, &session_id)
                };
                let write = if self.db_writer.is_dirty() {
                    DbWrite::Full(Box::new(db::snapshot_all(&store)))
                } else {
                    DbWrite::batch(db::batch_for_removal(&provider, &session_id, removed_at))
                };
                if self.db_writer.submit_with_reply(write, conn_id) {
                    DispatchOutcome::PendingPersist
                } else {
                    DispatchOutcome::Reply(Response::error("server shutting down"))
                }
            }
            Request::Memo {
                provider,
                session_id,
                memo,
            } => {
                let Ok(mut store) = self.state.write() else {
                    return DispatchOutcome::Reply(Response::error("store lock poisoned"));
                };
                if self.shutdown.load(Ordering::Acquire) {
                    return DispatchOutcome::Reply(Response::error("server shutting down"));
                }
                let changed = store.set_memo(&provider, &session_id, &memo);
                let dirty = self.db_writer.is_dirty();
                if !changed && !dirty {
                    return DispatchOutcome::Reply(Response::ok());
                }
                let write = if dirty {
                    DbWrite::Full(Box::new(db::snapshot_all(&store)))
                } else {
                    DbWrite::batch(db::batch_for_memo(&provider, &session_id, &memo))
                };
                if self.db_writer.submit_with_reply(write, conn_id) {
                    DispatchOutcome::PendingPersist
                } else {
                    DispatchOutcome::Reply(Response::error("server shutting down"))
                }
            }
        }
    }

    fn on_disconnect(&self, conn_id: u64, has_persistent: bool) {
        if !has_persistent || self.shutdown.load(Ordering::Acquire) {
            return;
        }
        {
            let Ok(mut store) = self.state.write() else {
                return;
            };
            if self.shutdown.load(Ordering::Acquire) {
                return;
            }
            let exited = store.disconnect(conn_id);
            if exited.is_empty() {
                return;
            }
            store.heartbeat();
            let write = if self.db_writer.is_dirty() {
                DbWrite::Full(Box::new(db::snapshot_all(&store)))
            } else {
                DbWrite::batch(db::batch_for_snapshots(&store, &exited))
            };
            self.db_writer.submit_detached(write);
        }
        self.wake.wake();
    }
}

fn serve(ctx: &AppContext) -> Result<()> {
    if ipc::ping(ctx).is_ok() {
        anyhow::bail!("agent-berth server is already running");
    }

    // Attach OS watches before the initial discovery so changes that happen
    // during startup (including `claude agents --json`) are queued rather than lost.
    let (prepared_watcher, fallback) = watcher::prepare(ctx.clone(), log);

    let db = Arc::new(db::open(ctx)?);
    let mut store = db::load(&db)?;
    store.on_server_start();
    // Discover before pruning so a memo written while the server was down is
    // not dropped for a session only discovery knows about.
    store.discover(ctx);
    if crate::providers::claude::last_fetch_failed() {
        fallback.claude_retry.store(true, Ordering::Relaxed);
    }
    store.prune(crate::store::now_ms(), crate::store::SESSION_RETENTION);
    db::persist_all(&db, &store)?;
    std::fs::write(ctx.pid_path(), std::process::id().to_string())
        .with_context(|| format!("write {}", ctx.pid_path().display()))?;

    let state = Arc::new(RwLock::new(store));
    let shutdown = Arc::new(AtomicBool::new(false));
    let last_prune = Arc::new(Mutex::new(Instant::now()));

    let mut reactor = Reactor::bind(ctx)?;
    let wake = reactor.wake_handle();
    install_shutdown(ctx, shutdown.clone(), wake.clone())?;

    let (db_writer, done_rx) = DbWriter::spawn(db, wake.clone());
    let db_handle = db_writer.handle();

    let watcher_handle = prepared_watcher.map(|prepared| {
        prepared.spawn(
            state.clone(),
            db_handle.clone(),
            wake.clone(),
            shutdown.clone(),
            last_prune.clone(),
        )
    });
    let notifier = watcher_handle.as_ref().map(|handle| handle.notifier());

    let core = ServerCore {
        ctx: ctx.clone(),
        state: state.clone(),
        db_writer: db_handle.clone(),
        wake: wake.clone(),
        fallback,
        notifier,
        shutdown: shutdown.clone(),
        last_prune,
    };

    log(format_args!("listening on {}", ctx.endpoint_display()));
    reactor.run(&core, &done_rx);

    drop(watcher_handle);
    if let Ok(mut store) = state.write() {
        store.heartbeat();
        let write = if db_handle.is_dirty() {
            DbWrite::Full(Box::new(db::snapshot_all(&store)))
        } else {
            DbWrite::batch(db::batch_for_heartbeats(&store))
        };
        db_handle.submit_detached(write);
    }
    db_writer.shutdown();
    cleanup(ctx);
    Ok(())
}

fn install_shutdown(ctx: &AppContext, shutdown: Arc<AtomicBool>, wake: WakeHandle) -> Result<()> {
    let wake_ctx = ctx.clone();
    ctrlc::set_handler(move || {
        let first = !shutdown.swap(true, Ordering::SeqCst);
        if first {
            wake.wake();
            return;
        }
        cleanup(&wake_ctx);
        std::process::exit(0);
    })
    .context("install signal handler")?;
    Ok(())
}

fn cleanup(ctx: &AppContext) {
    let _ = std::fs::remove_file(ctx.pid_path());
    #[cfg(unix)]
    let _ = std::fs::remove_file(ctx.socket_path());
}

#[cfg(unix)]
mod unix_reactor {
    use super::*;
    use std::io::{self, ErrorKind, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::AtomicI32;

    #[derive(Clone)]
    pub(crate) struct WakeHandle {
        fd: Arc<AtomicI32>,
    }

    impl WakeHandle {
        #[cfg(test)]
        pub(super) fn noop_for_test() -> Self {
            Self {
                fd: Arc::new(AtomicI32::new(-1)),
            }
        }

        pub(crate) fn wake(&self) {
            let fd = self.fd.load(Ordering::Acquire);
            if fd >= 0 {
                let byte = 1u8;
                unsafe {
                    let _ = libc::write(fd, (&raw const byte).cast(), 1);
                }
            }
        }
    }

    struct WakePipe {
        read_fd: OwnedFd,
        _write_fd: OwnedFd,
        shared_write: Arc<AtomicI32>,
    }

    impl WakePipe {
        fn new() -> Result<Self> {
            let mut fds = [0 as libc::c_int; 2];
            if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
                return Err(io::Error::last_os_error()).context("create server wake pipe");
            }
            let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
            let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
            configure_fd(read_fd.as_raw_fd())?;
            configure_fd(write_fd.as_raw_fd())?;
            let shared_write = Arc::new(AtomicI32::new(write_fd.as_raw_fd()));
            Ok(Self {
                read_fd,
                _write_fd: write_fd,
                shared_write,
            })
        }

        fn handle(&self) -> WakeHandle {
            WakeHandle {
                fd: self.shared_write.clone(),
            }
        }

        fn drain(&self) {
            let mut buf = [0u8; 64];
            loop {
                let n = unsafe {
                    libc::read(self.read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
                };
                if n <= 0 {
                    break;
                }
            }
        }
    }

    impl Drop for WakePipe {
        fn drop(&mut self) {
            self.shared_write.store(-1, Ordering::Release);
        }
    }

    fn configure_fd(fd: libc::c_int) -> Result<()> {
        unsafe {
            let fd_flags = libc::fcntl(fd, libc::F_GETFD);
            if fd_flags < 0 {
                return Err(io::Error::last_os_error()).context("fcntl F_GETFD");
            }
            if libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) < 0 {
                return Err(io::Error::last_os_error()).context("fcntl F_SETFD");
            }
            let fl_flags = libc::fcntl(fd, libc::F_GETFL);
            if fl_flags < 0 {
                return Err(io::Error::last_os_error()).context("fcntl F_GETFL");
            }
            if libc::fcntl(fd, libc::F_SETFL, fl_flags | libc::O_NONBLOCK) < 0 {
                return Err(io::Error::last_os_error()).context("fcntl F_SETFL");
            }
        }
        Ok(())
    }

    struct Conn {
        id: u64,
        stream: UnixStream,
        read_buf: Vec<u8>,
        write_buf: Vec<u8>,
        write_pos: usize,
        has_persistent: bool,
        state: ConnState,
        last_activity: Instant,
        closed: bool,
    }

    impl Conn {
        fn new(id: u64, stream: UnixStream, now: Instant) -> Self {
            Self {
                id,
                stream,
                read_buf: Vec::new(),
                write_buf: Vec::new(),
                write_pos: 0,
                has_persistent: false,
                state: ConnState::Reading,
                last_activity: now,
                closed: false,
            }
        }

        fn queue_response(&mut self, response: &Response, now: Instant) {
            self.write_buf = encode_response(response);
            self.write_pos = 0;
            self.last_activity = now;
        }

        fn flush_write(&mut self, now: Instant) {
            while self.write_pos < self.write_buf.len() {
                match self.stream.write(&self.write_buf[self.write_pos..]) {
                    Ok(0) => {
                        self.closed = true;
                        return;
                    }
                    Ok(n) => {
                        self.write_pos += n;
                        self.last_activity = now;
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err) if err.kind() == ErrorKind::WouldBlock => return,
                    Err(err) => {
                        if !matches!(
                            err.kind(),
                            ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
                        ) {
                            log(format_args!("connection write: {err}"));
                        }
                        self.closed = true;
                        return;
                    }
                }
            }
            if !self.write_buf.is_empty() {
                self.write_buf.clear();
                self.write_pos = 0;
                if self.state == ConnState::ClosingAfterWrite {
                    self.closed = true;
                }
            }
        }
    }

    pub(super) struct Reactor {
        listener: UnixListener,
        wake_pipe: WakePipe,
    }

    impl Reactor {
        pub(super) fn bind(ctx: &AppContext) -> Result<Self> {
            let listener = ipc::bind_unix(ctx)?;
            let wake_pipe = WakePipe::new()?;
            Ok(Self {
                listener,
                wake_pipe,
            })
        }

        pub(super) fn wake_handle(&self) -> WakeHandle {
            self.wake_pipe.handle()
        }

        pub(super) fn run(&mut self, core: &ServerCore, done_rx: &mpsc::Receiver<PersistDone>) {
            let mut conns: HashMap<u64, Conn> = HashMap::new();
            let mut next_conn_id = 1u64;
            let mut accept_backoff = AcceptBackoff::default();
            let mut pollfds: Vec<libc::pollfd> = Vec::new();
            let mut conn_ids: Vec<u64> = Vec::new();

            loop {
                self.wake_pipe.drain();
                if core.shutdown.load(Ordering::Acquire) {
                    break;
                }

                let now = Instant::now();
                drain_persist_completions(done_rx, &mut conns, core, now);
                notify_watchers(&mut conns, core, now);
                expire_timed_out(&mut conns, core, now);
                reap_closed(&mut conns, core);

                let timeout_ms = compute_poll_timeout(&conns, &accept_backoff, now);

                pollfds.clear();
                conn_ids.clear();
                pollfds.push(libc::pollfd {
                    fd: self.wake_pipe.read_fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                let poll_listener = !accept_backoff.is_paused(now) && conns.len() < MAX_CONNECTIONS;
                if poll_listener {
                    pollfds.push(libc::pollfd {
                        fd: self.listener.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
                for (&id, conn) in &conns {
                    let mut events: libc::c_short = 0;
                    if !conn.write_buf.is_empty() {
                        events |= libc::POLLOUT;
                    } else if matches!(conn.state, ConnState::Reading | ConnState::Watching { .. })
                    {
                        events |= libc::POLLIN;
                    }
                    pollfds.push(libc::pollfd {
                        fd: conn.stream.as_raw_fd(),
                        events,
                        revents: 0,
                    });
                    conn_ids.push(id);
                }

                let ret = unsafe {
                    libc::poll(
                        pollfds.as_mut_ptr(),
                        pollfds.len() as libc::nfds_t,
                        timeout_ms,
                    )
                };
                if ret < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == ErrorKind::Interrupted {
                        continue;
                    }
                    log(format_args!("poll: {err}"));
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }

                let now = Instant::now();
                if core.shutdown.load(Ordering::Acquire) {
                    break;
                }

                let mut idx = 1;
                if poll_listener {
                    if pollfds[idx].revents & (libc::POLLIN | libc::POLLERR) != 0 {
                        accept_pending(
                            &self.listener,
                            &mut conns,
                            &mut next_conn_id,
                            &mut accept_backoff,
                            now,
                        );
                    }
                    idx += 1;
                }

                let mut seq_may_have_changed = false;
                for (offset, &conn_id) in conn_ids.iter().enumerate() {
                    let revents = pollfds[idx + offset].revents;
                    if revents == 0 {
                        continue;
                    }
                    let Some(conn) = conns.get_mut(&conn_id) else {
                        continue;
                    };
                    if revents & libc::POLLOUT != 0 {
                        conn.flush_write(now);
                    }
                    if !conn.closed
                        && revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
                        && conn.write_buf.is_empty()
                    {
                        read_and_process(conn, core, now, &mut seq_may_have_changed);
                    } else if !conn.closed
                        && conn.write_buf.is_empty()
                        && conn.state == ConnState::Reading
                        && !conn.read_buf.is_empty()
                    {
                        process_buffered_frames(conn, core, now, &mut seq_may_have_changed);
                    }
                }

                if reap_closed(&mut conns, core) {
                    seq_may_have_changed = true;
                }

                if seq_may_have_changed {
                    notify_watchers(&mut conns, core, Instant::now());
                }
            }
        }
    }

    fn accept_pending(
        listener: &UnixListener,
        conns: &mut HashMap<u64, Conn>,
        next_conn_id: &mut u64,
        backoff: &mut AcceptBackoff,
        now: Instant,
    ) {
        while conns.len() < MAX_CONNECTIONS {
            match listener.accept() {
                Ok((stream, _)) => {
                    backoff.on_success();
                    if let Err(err) = configure_fd(stream.as_raw_fd()) {
                        log(format_args!("configure accepted socket: {err:#}"));
                        continue;
                    }
                    let id = *next_conn_id;
                    *next_conn_id += 1;
                    conns.insert(id, Conn::new(id, stream, now));
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => {
                    if backoff.on_error(now) {
                        log(format_args!("accept: {err}"));
                    }
                    break;
                }
            }
        }
    }

    fn read_and_process(
        conn: &mut Conn,
        core: &ServerCore,
        now: Instant,
        seq_may_have_changed: &mut bool,
    ) {
        let mut chunk = [0u8; READ_CHUNK_BYTES];
        loop {
            match conn.stream.read(&mut chunk) {
                Ok(0) => {
                    conn.closed = true;
                    return;
                }
                Ok(n) => {
                    conn.last_activity = now;
                    conn.read_buf.extend_from_slice(&chunk[..n]);
                    if conn.read_buf.len() > MAX_REQUEST_BYTES + READ_CHUNK_BYTES {
                        conn.read_buf.clear();
                        conn.queue_response(&Response::error("IPC request too large"), now);
                        conn.state = ConnState::ClosingAfterWrite;
                        conn.flush_write(now);
                        return;
                    }
                    if conn.state == ConnState::Reading {
                        process_buffered_frames(conn, core, now, seq_may_have_changed);
                        if conn.closed
                            || !conn.write_buf.is_empty()
                            || conn.state != ConnState::Reading
                        {
                            return;
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => {
                    if !matches!(
                        err.kind(),
                        ErrorKind::BrokenPipe
                            | ErrorKind::ConnectionReset
                            | ErrorKind::UnexpectedEof
                    ) {
                        log(format_args!("connection read: {err}"));
                    }
                    conn.closed = true;
                    return;
                }
            }
        }
    }

    fn process_buffered_frames(
        conn: &mut Conn,
        core: &ServerCore,
        now: Instant,
        seq_may_have_changed: &mut bool,
    ) {
        while !conn.closed && conn.write_buf.is_empty() && conn.state == ConnState::Reading {
            match take_next_frame(&mut conn.read_buf) {
                FrameStatus::Incomplete => break,
                FrameStatus::TooLarge => {
                    conn.queue_response(&Response::error("IPC request too large"), now);
                    conn.state = ConnState::ClosingAfterWrite;
                    conn.flush_write(now);
                    break;
                }
                FrameStatus::InvalidUtf8 => {
                    conn.queue_response(&Response::error("invalid UTF-8 IPC request"), now);
                    conn.state = ConnState::ClosingAfterWrite;
                    conn.flush_write(now);
                    break;
                }
                FrameStatus::Line(line) => {
                    if line.trim().is_empty() {
                        conn.closed = true;
                        break;
                    }
                    let request: Request = match serde_json::from_str(&line) {
                        Ok(req) => req,
                        Err(err) => {
                            log(format_args!("connection: {err}"));
                            conn.closed = true;
                            break;
                        }
                    };
                    let mutates = matches!(
                        request,
                        Request::Notify { .. } | Request::Remove { .. } | Request::Memo { .. }
                    );
                    match core.dispatch(request, conn.id, &mut conn.has_persistent) {
                        DispatchOutcome::Reply(response) => {
                            if mutates {
                                *seq_may_have_changed = true;
                            }
                            conn.queue_response(&response, now);
                            conn.flush_write(now);
                        }
                        DispatchOutcome::PendingPersist => {
                            *seq_may_have_changed = true;
                            conn.state = ConnState::AwaitingPersist;
                            break;
                        }
                        DispatchOutcome::Watch { since, deadline } => {
                            conn.state = ConnState::Watching { since, deadline };
                            break;
                        }
                    }
                }
            }
        }
    }

    fn drain_persist_completions(
        done_rx: &mpsc::Receiver<PersistDone>,
        conns: &mut HashMap<u64, Conn>,
        core: &ServerCore,
        now: Instant,
    ) {
        let mut seq_may_have_changed = false;
        while let Ok(done) = done_rx.try_recv() {
            let Some(conn) = conns.get_mut(&done.conn_id) else {
                continue;
            };
            if conn.state != ConnState::AwaitingPersist {
                continue;
            }
            let response = match done.result {
                Ok(()) => Response::ok(),
                Err(err) => Response::error(err.to_string()),
            };
            conn.state = ConnState::Reading;
            conn.queue_response(&response, now);
            conn.flush_write(now);
            if !conn.closed && conn.write_buf.is_empty() && !conn.read_buf.is_empty() {
                process_buffered_frames(conn, core, now, &mut seq_may_have_changed);
            }
        }
    }

    fn notify_watchers(conns: &mut HashMap<u64, Conn>, core: &ServerCore, now: Instant) {
        let cur_seq = core.current_seq();
        let mut seq_may_have_changed = false;
        for conn in conns.values_mut() {
            if let ConnState::Watching { since, deadline } = conn.state {
                let response = if cur_seq > since {
                    Some(Response::watched(cur_seq, true))
                } else if now >= deadline {
                    Some(Response::watched(cur_seq, false))
                } else {
                    None
                };
                if let Some(response) = response {
                    conn.state = ConnState::Reading;
                    conn.queue_response(&response, now);
                    conn.flush_write(now);
                    if !conn.closed && conn.write_buf.is_empty() && !conn.read_buf.is_empty() {
                        process_buffered_frames(conn, core, now, &mut seq_may_have_changed);
                    }
                }
            }
        }
    }

    fn expire_timed_out(conns: &mut HashMap<u64, Conn>, core: &ServerCore, now: Instant) {
        let mut expired = Vec::new();
        for (&id, conn) in conns.iter() {
            if matches!(conn.state, ConnState::Watching { .. }) {
                continue;
            }
            if let Some(deadline) = conn_io_deadline(
                conn.state,
                conn.has_persistent,
                conn.read_buf.is_empty(),
                conn.write_buf.is_empty(),
                conn.last_activity,
            ) && now >= deadline
            {
                expired.push((id, conn.has_persistent));
            }
        }
        for (id, has_persistent) in expired {
            conns.remove(&id);
            if has_persistent {
                core.on_disconnect(id, true);
            }
        }
    }

    fn reap_closed(conns: &mut HashMap<u64, Conn>, core: &ServerCore) -> bool {
        let closed: Vec<(u64, bool)> = conns
            .iter()
            .filter(|(_, conn)| conn.closed)
            .map(|(&id, conn)| (id, conn.has_persistent))
            .collect();
        let mut disconnected = false;
        for (id, has_persistent) in closed {
            conns.remove(&id);
            if has_persistent {
                core.on_disconnect(id, true);
                disconnected = true;
            }
        }
        disconnected
    }

    fn compute_poll_timeout(
        conns: &HashMap<u64, Conn>,
        accept_backoff: &AcceptBackoff,
        now: Instant,
    ) -> libc::c_int {
        let mut earliest = accept_backoff.resume_at(now);
        for conn in conns.values() {
            if let Some(deadline) = conn_io_deadline(
                conn.state,
                conn.has_persistent,
                conn.read_buf.is_empty(),
                conn.write_buf.is_empty(),
                conn.last_activity,
            ) {
                earliest = Some(match earliest {
                    Some(cur) => cur.min(deadline),
                    None => deadline,
                });
            }
        }
        match earliest {
            None => -1,
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(now);
                if remaining.is_zero() {
                    0
                } else {
                    remaining.as_millis().clamp(1, i32::MAX as u128) as libc::c_int
                }
            }
        }
    }
}

#[cfg(unix)]
use unix_reactor::Reactor;
#[cfg(unix)]
pub(crate) use unix_reactor::WakeHandle;

#[cfg(windows)]
mod win_reactor {
    use super::*;
    use std::io;
    use std::sync::atomic::AtomicUsize;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile,
        WriteFile,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED,
        PostQueuedCompletionStatus,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::INFINITE;

    const WAKE_KEY: usize = 0;

    #[derive(Clone)]
    pub(crate) struct WakeHandle {
        iocp: Arc<AtomicUsize>,
    }

    impl WakeHandle {
        #[cfg(test)]
        pub(super) fn noop_for_test() -> Self {
            Self {
                iocp: Arc::new(AtomicUsize::new(0)),
            }
        }

        pub(crate) fn wake(&self) {
            let raw = self.iocp.load(Ordering::Acquire);
            if raw != 0 {
                unsafe {
                    PostQueuedCompletionStatus(raw as HANDLE, 0, WAKE_KEY, std::ptr::null_mut());
                }
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum OpKind {
        Accept,
        Read,
        Write,
    }

    #[repr(C)]
    struct IoOp {
        overlapped: OVERLAPPED,
        conn_id: u64,
        kind: OpKind,
        handle: HANDLE,
        buf: Vec<u8>,
    }

    struct Conn {
        id: u64,
        handle: HANDLE,
        read_buf: Vec<u8>,
        write_buf: Vec<u8>,
        write_pos: usize,
        read_pending: bool,
        write_pending: bool,
        has_persistent: bool,
        state: ConnState,
        last_activity: Instant,
        closed: bool,
    }

    impl Conn {
        fn new(id: u64, handle: HANDLE, now: Instant) -> Self {
            Self {
                id,
                handle,
                read_buf: Vec::new(),
                write_buf: Vec::new(),
                write_pos: 0,
                read_pending: false,
                write_pending: false,
                has_persistent: false,
                state: ConnState::Reading,
                last_activity: now,
                closed: false,
            }
        }

        fn queue_response(&mut self, response: &Response, now: Instant) {
            self.write_buf = encode_response(response);
            self.write_pos = 0;
            self.last_activity = now;
        }
    }

    pub(super) struct Reactor {
        iocp: HANDLE,
        shared_iocp: Arc<AtomicUsize>,
        pipe_path: widestring::U16CString,
        sd: ipc::OwnedSecurityDescriptor,
        first_handle: Option<HANDLE>,
    }

    impl Drop for Reactor {
        fn drop(&mut self) {
            self.shared_iocp.store(0, Ordering::Release);
            if let Some(handle) = self.first_handle.take() {
                unsafe {
                    CloseHandle(handle);
                }
            }
            if !self.iocp.is_null() && self.iocp != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.iocp);
                }
            }
        }
    }

    impl Reactor {
        pub(super) fn bind(ctx: &AppContext) -> Result<Self> {
            let pipe_path = ipc::windows_pipe_path(ctx)?;
            let sd = ipc::pipe_security_descriptor()?;
            let iocp =
                unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1) };
            if iocp.is_null() {
                return Err(io::Error::last_os_error()).context("CreateIoCompletionPort");
            }
            let first = match create_pipe_instance(&pipe_path, &sd, true) {
                Ok(handle) => handle,
                Err(err) => {
                    unsafe {
                        CloseHandle(iocp);
                    }
                    return Err(err);
                }
            };
            let shared_iocp = Arc::new(AtomicUsize::new(iocp as usize));
            Ok(Self {
                iocp,
                shared_iocp,
                pipe_path,
                sd,
                first_handle: Some(first),
            })
        }

        pub(super) fn wake_handle(&self) -> WakeHandle {
            WakeHandle {
                iocp: self.shared_iocp.clone(),
            }
        }

        pub(super) fn run(&mut self, core: &ServerCore, done_rx: &mpsc::Receiver<PersistDone>) {
            let mut conns: HashMap<u64, Conn> = HashMap::new();
            let mut next_conn_id = 1u64;
            let mut accept_backoff = AcceptBackoff::default();
            let mut accept_handle: Option<HANDLE> = None;
            let mut pending_ops = 0usize;

            loop {
                if core.shutdown.load(Ordering::Acquire) {
                    break;
                }
                let now = Instant::now();
                self.ensure_accept(
                    &mut accept_handle,
                    &mut conns,
                    &mut next_conn_id,
                    &mut accept_backoff,
                    &mut pending_ops,
                    now,
                );
                drain_persist_completions(done_rx, &mut conns, &mut pending_ops, now);
                notify_watchers(&mut conns, core, &mut pending_ops, now);
                expire_timed_out(&mut conns, core, now);
                post_pending_io(&mut conns, &mut pending_ops);
                reap_closed(&mut conns, core);

                let timeout_ms = compute_wait_ms(&conns, &accept_backoff, now);
                let mut bytes = 0u32;
                let mut key = 0usize;
                let mut overlapped_ptr: *mut OVERLAPPED = std::ptr::null_mut();
                let ok = unsafe {
                    GetQueuedCompletionStatus(
                        self.iocp,
                        &raw mut bytes,
                        &raw mut key,
                        &raw mut overlapped_ptr,
                        timeout_ms,
                    )
                };
                if overlapped_ptr.is_null() {
                    if ok == 0 {
                        let code = unsafe { GetLastError() };
                        if code != WAIT_TIMEOUT {
                            log(format_args!(
                                "GetQueuedCompletionStatus: {}",
                                io::Error::from_raw_os_error(code as i32)
                            ));
                        }
                    }
                    continue;
                }

                pending_ops = pending_ops.saturating_sub(1);
                let op = unsafe { Box::from_raw(overlapped_ptr.cast::<IoOp>()) };
                let now = Instant::now();
                let mut seq_may_have_changed = false;

                match op.kind {
                    OpKind::Accept => {
                        accept_handle = None;
                        if ok != 0 && !core.shutdown.load(Ordering::Acquire) {
                            accept_backoff.on_success();
                            let id = op.conn_id;
                            conns.insert(id, Conn::new(id, op.handle, now));
                        } else {
                            unsafe {
                                CloseHandle(op.handle);
                            }
                            if !core.shutdown.load(Ordering::Acquire)
                                && accept_backoff.on_error(now)
                            {
                                log(format_args!("accept: {}", io::Error::last_os_error()));
                            }
                        }
                    }
                    OpKind::Read => {
                        if let Some(conn) = conns.get_mut(&op.conn_id) {
                            conn.read_pending = false;
                            if ok == 0 || bytes == 0 {
                                conn.closed = true;
                            } else if !conn.closed {
                                conn.last_activity = now;
                                conn.read_buf.extend_from_slice(&op.buf[..bytes as usize]);
                                if conn.read_buf.len() > MAX_REQUEST_BYTES + READ_CHUNK_BYTES {
                                    conn.read_buf.clear();
                                    conn.queue_response(
                                        &Response::error("IPC request too large"),
                                        now,
                                    );
                                    conn.state = ConnState::ClosingAfterWrite;
                                } else if conn.state == ConnState::Reading
                                    && conn.write_buf.is_empty()
                                {
                                    process_buffered_frames(
                                        conn,
                                        core,
                                        now,
                                        &mut seq_may_have_changed,
                                    );
                                }
                            }
                        }
                    }
                    OpKind::Write => {
                        if let Some(conn) = conns.get_mut(&op.conn_id) {
                            conn.write_pending = false;
                            if ok == 0 || bytes == 0 {
                                conn.closed = true;
                            } else if !conn.closed {
                                conn.last_activity = now;
                                conn.write_pos += bytes as usize;
                                if conn.write_pos >= conn.write_buf.len() {
                                    conn.write_buf.clear();
                                    conn.write_pos = 0;
                                    if conn.state == ConnState::ClosingAfterWrite {
                                        conn.closed = true;
                                    } else if conn.state == ConnState::Reading
                                        && !conn.read_buf.is_empty()
                                    {
                                        process_buffered_frames(
                                            conn,
                                            core,
                                            now,
                                            &mut seq_may_have_changed,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                reap_closed(&mut conns, core);
                if seq_may_have_changed {
                    notify_watchers(&mut conns, core, &mut pending_ops, Instant::now());
                }
            }

            if let Some(handle) = accept_handle.take() {
                unsafe {
                    CancelIoEx(handle, std::ptr::null());
                    CloseHandle(handle);
                }
            }
            for (_, conn) in conns.drain() {
                unsafe {
                    CancelIoEx(conn.handle, std::ptr::null());
                    CloseHandle(conn.handle);
                }
            }
            while pending_ops > 0 {
                let mut bytes = 0u32;
                let mut key = 0usize;
                let mut overlapped_ptr: *mut OVERLAPPED = std::ptr::null_mut();
                let ok = unsafe {
                    GetQueuedCompletionStatus(
                        self.iocp,
                        &raw mut bytes,
                        &raw mut key,
                        &raw mut overlapped_ptr,
                        1000,
                    )
                };
                if !overlapped_ptr.is_null() {
                    pending_ops = pending_ops.saturating_sub(1);
                    let op = unsafe { Box::from_raw(overlapped_ptr.cast::<IoOp>()) };
                    if op.kind == OpKind::Accept {
                        // Already closed above if accept_handle matched.
                    }
                } else if ok == 0 {
                    break;
                }
            }
        }

        fn ensure_accept(
            &mut self,
            accept_handle: &mut Option<HANDLE>,
            conns: &mut HashMap<u64, Conn>,
            next_conn_id: &mut u64,
            backoff: &mut AcceptBackoff,
            pending_ops: &mut usize,
            now: Instant,
        ) {
            while accept_handle.is_none()
                && !backoff.is_paused(now)
                && conns.len() < MAX_CONNECTIONS
            {
                let handle = match self.first_handle.take() {
                    Some(handle) => handle,
                    None => match create_pipe_instance(&self.pipe_path, &self.sd, false) {
                        Ok(handle) => handle,
                        Err(err) => {
                            if backoff.on_error(now) {
                                log(format_args!("accept: {err:#}"));
                            }
                            return;
                        }
                    },
                };
                let id = *next_conn_id;
                *next_conn_id += 1;
                let assoc = unsafe { CreateIoCompletionPort(handle, self.iocp, id as usize, 0) };
                if assoc.is_null() {
                    let err = io::Error::last_os_error();
                    unsafe {
                        CloseHandle(handle);
                    }
                    if backoff.on_error(now) {
                        log(format_args!("accept iocp: {err}"));
                    }
                    return;
                }
                let op = Box::into_raw(Box::new(IoOp {
                    overlapped: OVERLAPPED::default(),
                    conn_id: id,
                    kind: OpKind::Accept,
                    handle,
                    buf: Vec::new(),
                }));
                let ok = unsafe { ConnectNamedPipe(handle, op.cast::<OVERLAPPED>()) };
                if ok != 0 {
                    *accept_handle = Some(handle);
                    *pending_ops += 1;
                    return;
                }
                let code = unsafe { GetLastError() };
                if code == ERROR_IO_PENDING {
                    *accept_handle = Some(handle);
                    *pending_ops += 1;
                    return;
                }
                let _ = unsafe { Box::from_raw(op) };
                if code == ERROR_PIPE_CONNECTED {
                    backoff.on_success();
                    conns.insert(id, Conn::new(id, handle, now));
                    continue;
                }
                unsafe {
                    CloseHandle(handle);
                }
                if backoff.on_error(now) {
                    log(format_args!(
                        "accept: {}",
                        io::Error::from_raw_os_error(code as i32)
                    ));
                }
                return;
            }
        }
    }

    fn create_pipe_instance(
        pipe_path: &widestring::U16CString,
        sd: &ipc::OwnedSecurityDescriptor,
        first: bool,
    ) -> Result<HANDLE> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.as_ptr(),
            bInheritHandle: 0,
        };
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let handle = unsafe {
            CreateNamedPipeW(
                pipe_path.as_ptr(),
                open_mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                65536,
                65536,
                0,
                &raw const sa,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error()).context("bind named pipe");
        }
        Ok(handle)
    }

    fn post_pending_io(conns: &mut HashMap<u64, Conn>, pending_ops: &mut usize) {
        for conn in conns.values_mut() {
            if conn.closed {
                continue;
            }
            if !conn.write_pending && conn.write_pos < conn.write_buf.len() {
                let slice = conn.write_buf[conn.write_pos..].to_vec();
                let len = slice.len().min(u32::MAX as usize) as u32;
                let op = Box::into_raw(Box::new(IoOp {
                    overlapped: OVERLAPPED::default(),
                    conn_id: conn.id,
                    kind: OpKind::Write,
                    handle: conn.handle,
                    buf: slice,
                }));
                let buf_ptr = unsafe { (*op).buf.as_ptr() };
                let ok = unsafe {
                    WriteFile(
                        conn.handle,
                        buf_ptr,
                        len,
                        std::ptr::null_mut(),
                        op.cast::<OVERLAPPED>(),
                    )
                };
                if ok != 0 || unsafe { GetLastError() } == ERROR_IO_PENDING {
                    conn.write_pending = true;
                    *pending_ops += 1;
                } else {
                    let _ = unsafe { Box::from_raw(op) };
                    conn.closed = true;
                    continue;
                }
            }
            if !conn.read_pending
                && conn.write_buf.is_empty()
                && matches!(conn.state, ConnState::Reading | ConnState::Watching { .. })
            {
                let op = Box::into_raw(Box::new(IoOp {
                    overlapped: OVERLAPPED::default(),
                    conn_id: conn.id,
                    kind: OpKind::Read,
                    handle: conn.handle,
                    buf: vec![0u8; READ_CHUNK_BYTES],
                }));
                let buf_ptr = unsafe { (*op).buf.as_mut_ptr() };
                let ok = unsafe {
                    ReadFile(
                        conn.handle,
                        buf_ptr,
                        READ_CHUNK_BYTES as u32,
                        std::ptr::null_mut(),
                        op.cast::<OVERLAPPED>(),
                    )
                };
                if ok != 0 || unsafe { GetLastError() } == ERROR_IO_PENDING {
                    conn.read_pending = true;
                    *pending_ops += 1;
                } else {
                    let _ = unsafe { Box::from_raw(op) };
                    conn.closed = true;
                }
            }
        }
    }

    fn process_buffered_frames(
        conn: &mut Conn,
        core: &ServerCore,
        now: Instant,
        seq_may_have_changed: &mut bool,
    ) {
        if conn.closed || !conn.write_buf.is_empty() || conn.state != ConnState::Reading {
            return;
        }
        match take_next_frame(&mut conn.read_buf) {
            FrameStatus::Incomplete => {}
            FrameStatus::TooLarge => {
                conn.queue_response(&Response::error("IPC request too large"), now);
                conn.state = ConnState::ClosingAfterWrite;
            }
            FrameStatus::InvalidUtf8 => {
                conn.queue_response(&Response::error("invalid UTF-8 IPC request"), now);
                conn.state = ConnState::ClosingAfterWrite;
            }
            FrameStatus::Line(line) => {
                if line.trim().is_empty() {
                    conn.closed = true;
                    return;
                }
                let request: Request = match serde_json::from_str(&line) {
                    Ok(req) => req,
                    Err(err) => {
                        log(format_args!("connection: {err}"));
                        conn.closed = true;
                        return;
                    }
                };
                let mutates = matches!(
                    request,
                    Request::Notify { .. } | Request::Remove { .. } | Request::Memo { .. }
                );
                match core.dispatch(request, conn.id, &mut conn.has_persistent) {
                    DispatchOutcome::Reply(response) => {
                        if mutates {
                            *seq_may_have_changed = true;
                        }
                        conn.queue_response(&response, now);
                    }
                    DispatchOutcome::PendingPersist => {
                        *seq_may_have_changed = true;
                        conn.state = ConnState::AwaitingPersist;
                    }
                    DispatchOutcome::Watch { since, deadline } => {
                        conn.state = ConnState::Watching { since, deadline };
                    }
                }
            }
        }
    }

    fn drain_persist_completions(
        done_rx: &mpsc::Receiver<PersistDone>,
        conns: &mut HashMap<u64, Conn>,
        pending_ops: &mut usize,
        now: Instant,
    ) {
        while let Ok(done) = done_rx.try_recv() {
            let Some(conn) = conns.get_mut(&done.conn_id) else {
                continue;
            };
            if conn.state != ConnState::AwaitingPersist {
                continue;
            }
            let response = match done.result {
                Ok(()) => Response::ok(),
                Err(err) => Response::error(err.to_string()),
            };
            conn.state = ConnState::Reading;
            conn.queue_response(&response, now);
        }
        post_pending_io(conns, pending_ops);
    }

    fn notify_watchers(
        conns: &mut HashMap<u64, Conn>,
        core: &ServerCore,
        pending_ops: &mut usize,
        now: Instant,
    ) {
        let cur_seq = core.current_seq();
        for conn in conns.values_mut() {
            if let ConnState::Watching { since, deadline } = conn.state {
                let response = if cur_seq > since {
                    Some(Response::watched(cur_seq, true))
                } else if now >= deadline {
                    Some(Response::watched(cur_seq, false))
                } else {
                    None
                };
                if let Some(response) = response {
                    conn.state = ConnState::Reading;
                    conn.queue_response(&response, now);
                }
            }
        }
        post_pending_io(conns, pending_ops);
    }

    fn expire_timed_out(conns: &mut HashMap<u64, Conn>, core: &ServerCore, now: Instant) {
        for conn in conns.values_mut() {
            if matches!(conn.state, ConnState::Watching { .. }) {
                continue;
            }
            if let Some(deadline) = conn_io_deadline(
                conn.state,
                conn.has_persistent,
                conn.read_buf.is_empty(),
                conn.write_buf.is_empty(),
                conn.last_activity,
            ) && now >= deadline
            {
                conn.closed = true;
            }
        }
        reap_closed(conns, core);
    }

    fn reap_closed(conns: &mut HashMap<u64, Conn>, core: &ServerCore) {
        let closed: Vec<u64> = conns
            .iter()
            .filter(|(_, conn)| conn.closed)
            .map(|(&id, _)| id)
            .collect();
        for id in closed {
            if let Some(conn) = conns.remove(&id) {
                unsafe {
                    CancelIoEx(conn.handle, std::ptr::null());
                    CloseHandle(conn.handle);
                }
                if conn.has_persistent {
                    core.on_disconnect(id, true);
                }
            }
        }
    }

    fn compute_wait_ms(
        conns: &HashMap<u64, Conn>,
        accept_backoff: &AcceptBackoff,
        now: Instant,
    ) -> u32 {
        let mut earliest = accept_backoff.resume_at(now);
        for conn in conns.values() {
            if let Some(deadline) = conn_io_deadline(
                conn.state,
                conn.has_persistent,
                conn.read_buf.is_empty(),
                conn.write_buf.is_empty(),
                conn.last_activity,
            ) {
                earliest = Some(match earliest {
                    Some(cur) => cur.min(deadline),
                    None => deadline,
                });
            }
        }
        match earliest {
            None => INFINITE,
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(now);
                if remaining.is_zero() {
                    0
                } else {
                    remaining.as_millis().clamp(1, (INFINITE - 1) as u128) as u32
                }
            }
        }
    }
}

#[cfg(windows)]
use win_reactor::Reactor;
#[cfg(windows)]
pub(crate) use win_reactor::WakeHandle;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_backoff_grows_caps_rate_limits_logs_and_resets() {
        let mut backoff = AcceptBackoff::default();
        let t0 = Instant::now();
        assert!(!backoff.is_paused(t0));
        assert!(backoff.on_error(t0));
        assert!(backoff.is_paused(t0 + Duration::from_millis(10)));
        assert!(!backoff.is_paused(t0 + ACCEPT_BACKOFF_INITIAL));

        // Second error immediately after does not spam logs and doubles backoff.
        let t1 = t0 + ACCEPT_BACKOFF_INITIAL;
        assert!(!backoff.on_error(t1));
        assert!(backoff.is_paused(t1 + Duration::from_millis(80)));
        assert!(!backoff.is_paused(t1 + Duration::from_millis(100)));

        // Repeated errors cap at ACCEPT_BACKOFF_MAX and log again once interval elapses.
        let mut t = t1;
        for _ in 0..8 {
            t += Duration::from_secs(1);
            let _ = backoff.on_error(t);
        }
        assert!(backoff.on_error(t + ACCEPT_LOG_INTERVAL));
        assert_eq!(backoff.delay, ACCEPT_BACKOFF_MAX);

        backoff.on_success();
        assert!(!backoff.is_paused(t + ACCEPT_LOG_INTERVAL));
        assert_eq!(backoff.delay, ACCEPT_BACKOFF_INITIAL);
    }

    #[test]
    fn take_next_frame_bounds_lines_with_and_without_newline() {
        let mut buf = b"{\"op\":\"ping\"}\n{\"op\":\"stats\"}\n".to_vec();
        match take_next_frame(&mut buf) {
            FrameStatus::Line(line) => assert_eq!(line, "{\"op\":\"ping\"}\n"),
            _ => panic!("expected first line"),
        }
        match take_next_frame(&mut buf) {
            FrameStatus::Line(line) => assert_eq!(line, "{\"op\":\"stats\"}\n"),
            _ => panic!("expected second line"),
        }
        assert!(matches!(take_next_frame(&mut buf), FrameStatus::Incomplete));

        let mut huge = vec![b'a'; MAX_REQUEST_BYTES + 1];
        assert!(matches!(take_next_frame(&mut huge), FrameStatus::TooLarge));
        assert!(huge.is_empty());

        let mut huge_with_nl = vec![b'a'; MAX_REQUEST_BYTES];
        huge_with_nl.push(b'\n');
        assert!(matches!(
            take_next_frame(&mut huge_with_nl),
            FrameStatus::TooLarge
        ));
    }

    #[test]
    fn persistent_idle_connections_have_no_io_deadline_but_mid_frame_and_writes_do() {
        let now = Instant::now();
        assert!(conn_io_deadline(ConnState::Reading, true, true, true, now).is_none());
        assert!(conn_io_deadline(ConnState::Reading, true, false, true, now).is_some());
        assert!(conn_io_deadline(ConnState::Reading, true, true, false, now).is_some());
        assert!(conn_io_deadline(ConnState::Reading, false, true, true, now).is_some());
        let watch_end = now + Duration::from_secs(60);
        assert_eq!(
            conn_io_deadline(
                ConnState::Watching {
                    since: 1,
                    deadline: watch_end
                },
                false,
                true,
                true,
                now
            ),
            Some(watch_end)
        );
    }

    #[test]
    fn failed_commit_marks_db_dirty_and_retry_persists_full_snapshot() {
        use std::sync::atomic::AtomicUsize;
        use tempfile::tempdir;

        let root = tempdir().unwrap();
        let ctx = AppContext::for_test(root.path(), &root.path().join("agent-berth"));
        let db = Arc::new(db::open(&ctx).unwrap());
        let state = Arc::new(RwLock::new(Store::default()));
        let wake = WakeHandle::noop_for_test();
        let attempts = Arc::new(AtomicUsize::new(0));
        let commit_db = db.clone();
        let commit_attempts = attempts.clone();
        let (db_writer, done_rx) = DbWriter::spawn_with_committer(wake.clone(), move |write| {
            let n = commit_attempts.fetch_add(1, Ordering::SeqCst);
            if n == 0 || n == 2 {
                anyhow::bail!("simulated disk full");
            }
            db::commit_write(&commit_db, write)
        });
        let core = ServerCore {
            ctx: ctx.clone(),
            state: state.clone(),
            db_writer: db_writer.handle(),
            wake,
            fallback: Arc::new(WatchFallback::default()),
            notifier: None,
            shutdown: Arc::new(AtomicBool::new(false)),
            last_prune: Arc::new(Mutex::new(Instant::now())),
        };

        // 1) Notify fails on attempt 0; retry with no-op PreToolUse must still commit Full.
        let mut persistent = false;
        let notify = Request::Notify {
            provider: "claude".into(),
            payload: serde_json::json!({
                "session_id": "s1",
                "hook_event_name": "UserPromptSubmit",
                "cwd": "/work"
            }),
            persistent: false,
        };
        assert!(matches!(
            core.dispatch(notify, 1, &mut persistent),
            DispatchOutcome::PendingPersist
        ));
        let first = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(first.result.is_err());
        assert!(core.db_writer.is_dirty());

        let retry_notify = Request::Notify {
            provider: "claude".into(),
            payload: serde_json::json!({
                "session_id": "s1",
                "hook_event_name": "PreToolUse",
                "cwd": "/work"
            }),
            persistent: false,
        };
        assert!(matches!(
            core.dispatch(retry_notify, 2, &mut persistent),
            DispatchOutcome::PendingPersist
        ));
        let second = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(second.result.is_ok());
        assert!(!core.db_writer.is_dirty());
        assert!(db::load(&db).unwrap().hooks["claude"].contains_key("s1"));

        // 2) Memo fails on attempt 2; identical retry must repair via Full commit.
        let memo = Request::Memo {
            provider: "claude".into(),
            session_id: "s1".into(),
            memo: "must survive".into(),
        };
        assert!(matches!(
            core.dispatch(memo.clone(), 3, &mut persistent),
            DispatchOutcome::PendingPersist
        ));
        let third = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(third.result.is_err());
        assert!(core.db_writer.is_dirty());

        assert!(matches!(
            core.dispatch(memo.clone(), 4, &mut persistent),
            DispatchOutcome::PendingPersist
        ));
        let fourth = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(fourth.result.is_ok());
        assert!(!core.db_writer.is_dirty());
        assert_eq!(
            db::load(&db).unwrap().memo("claude", "s1"),
            Some("must survive")
        );

        // 3) Once clean, identical memo takes the no-op shortcut with zero DB writes.
        assert!(matches!(
            core.dispatch(memo, 5, &mut persistent),
            DispatchOutcome::Reply(Response::Ok { .. })
        ));
        assert_eq!(attempts.load(Ordering::SeqCst), 4);

        db_writer.shutdown();
    }
}
