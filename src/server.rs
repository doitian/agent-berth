use std::io::{BufRead, BufReader, ErrorKind, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use interprocess::local_socket::Stream;
use interprocess::local_socket::traits::ListenerExt;
use redb::Database;

use crate::db;
use crate::ipc;
use crate::paths::Context as AppContext;
use crate::protocol::{Request, Response};
use crate::store::{Change, Store};
use crate::watcher::{self, WatchFallback, WatcherNotifier};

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

    let listener = ipc::bind(ctx)?;
    let state = Arc::new(Mutex::new(store));
    let shutdown = Arc::new(AtomicBool::new(false));
    let last_prune = Arc::new(Mutex::new(Instant::now()));
    install_shutdown(ctx, state.clone(), db.clone(), shutdown.clone())?;

    let watcher_handle = prepared_watcher.map(|prepared| {
        prepared.spawn(
            state.clone(),
            db.clone(),
            shutdown.clone(),
            last_prune.clone(),
        )
    });
    let notifier = watcher_handle.as_ref().map(|handle| handle.notifier());

    let next_conn_id = AtomicU64::new(1);

    log(format_args!("listening on {}", ctx.endpoint_display()));
    for conn in listener.incoming() {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        match conn {
            Ok(stream) => {
                let conn_id = next_conn_id.fetch_add(1, Ordering::Relaxed);
                let state = state.clone();
                let db = db.clone();
                let ctx = ctx.clone();
                let fallback = fallback.clone();
                let shutdown = shutdown.clone();
                let last_prune = last_prune.clone();
                let notifier = notifier.clone();
                thread::spawn(move || {
                    if let Err(err) = handle(
                        stream,
                        conn_id,
                        &state,
                        &db,
                        &ctx,
                        &fallback,
                        notifier.as_ref(),
                        &shutdown,
                        &last_prune,
                    ) {
                        log(format_args!("connection: {err:#}"));
                    }
                });
            }
            Err(err) => {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                log(format_args!("accept: {err}"));
            }
        }
    }

    drop(watcher_handle);
    if let Ok(mut store) = state.lock() {
        store.heartbeat();
        let _ = db::persist_heartbeats(&db, &store);
    }
    cleanup(ctx);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle(
    stream: Stream,
    conn_id: u64,
    state: &Mutex<Store>,
    db: &Database,
    ctx: &AppContext,
    fallback: &WatchFallback,
    notifier: Option<&WatcherNotifier>,
    shutdown: &AtomicBool,
    last_prune: &Mutex<Instant>,
) -> Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let mut has_persistent = false;
    let mut result = Ok(());

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof
                ) =>
            {
                break;
            }
            Err(err) => {
                result = Err(err.into());
                break;
            }
        }
        if line.trim().is_empty() {
            break;
        }
        let request: Request = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(err) => {
                result = Err(err.into());
                break;
            }
        };
        let lists = matches!(
            request,
            Request::List { .. } | Request::ListAll | Request::ListStored | Request::Stats
        );
        if lists {
            watcher::refresh_for_query(ctx, fallback, notifier, state, db, shutdown, last_prune);
        }
        let response = dispatch(
            request,
            conn_id,
            &mut has_persistent,
            state,
            db,
            notifier,
            shutdown,
            last_prune,
        );
        let mut out = serde_json::to_vec(&response)?;
        out.push(b'\n');
        let stream = reader.get_mut();
        if let Err(err) = stream.write_all(&out).and_then(|()| stream.flush()) {
            if !matches!(
                err.kind(),
                ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
            ) {
                result = Err(err.into());
            }
            break;
        }
    }

    if has_persistent
        && !shutdown.load(Ordering::Acquire)
        && let Ok(mut store) = state.lock()
        && !shutdown.load(Ordering::Acquire)
    {
        let exited = store.disconnect(conn_id);
        if !exited.is_empty() {
            store.heartbeat();
            let _ = db::persist_snapshots_batch(db, &store, &exited);
        }
    }

    result
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    request: Request,
    conn_id: u64,
    has_persistent: &mut bool,
    state: &Mutex<Store>,
    db: &Database,
    notifier: Option<&WatcherNotifier>,
    shutdown: &AtomicBool,
    last_prune: &Mutex<Instant>,
) -> Response {
    match request {
        Request::Ping => Response::ok(),
        Request::Notify {
            provider,
            payload,
            persistent,
        } => match state.lock() {
            Ok(mut store) => {
                if shutdown.load(Ordering::Acquire) {
                    return Response::error("server shutting down");
                }
                match store.update(&provider, payload) {
                    Ok(change) => {
                        if persistent
                            && let Change::Snapshot {
                                ref provider,
                                ref instance,
                            } = change
                        {
                            store.mark_connected(provider, instance, conn_id);
                            *has_persistent = true;
                        }
                        if matches!(change, Change::Hooks { .. })
                            && let Some(notifier) = notifier
                        {
                            notifier.schedule_reconcile(&provider);
                        }
                        store.heartbeat();
                        let persist = if watcher::maybe_prune(&mut store, last_prune) {
                            db::persist_all(db, &store)
                        } else {
                            db::persist_change(db, &store, &change)
                        };
                        match persist {
                            Ok(()) => Response::ok(),
                            Err(err) => Response::error(err.to_string()),
                        }
                    }
                    Err(err) => Response::error(err.to_string()),
                }
            }
            Err(_) => Response::error("store lock poisoned"),
        },
        Request::List { resumable, idle_ms } => match state.lock() {
            Ok(store) => {
                let sessions = if resumable {
                    store.resumable(idle_ms.map(Duration::from_millis))
                } else {
                    store.active()
                };
                Response::sessions(sessions)
            }
            Err(_) => Response::error("store lock poisoned"),
        },
        Request::ListAll => match state.lock() {
            Ok(store) => Response::sessions(store.listed()),
            Err(_) => Response::error("store lock poisoned"),
        },
        Request::ListStored => match state.lock() {
            Ok(store) => Response::sessions(store.stored()),
            Err(_) => Response::error("store lock poisoned"),
        },
        Request::Stats => match state.lock() {
            Ok(store) => Response::stats(store.stats()),
            Err(_) => Response::error("store lock poisoned"),
        },
        Request::Remove {
            provider,
            session_id,
            manual,
        } => match state.lock() {
            Ok(mut store) => {
                if shutdown.load(Ordering::Acquire) {
                    return Response::error("server shutting down");
                }
                let removed_at = if manual {
                    store.mark_removed(&provider, &session_id)
                } else {
                    store.mark_resumed(&provider, &session_id)
                };
                match db::persist_removal(db, &provider, &session_id, removed_at) {
                    Ok(()) => Response::ok(),
                    Err(err) => Response::error(err.to_string()),
                }
            }
            Err(_) => Response::error("store lock poisoned"),
        },
        Request::Memo {
            provider,
            session_id,
            memo,
        } => match state.lock() {
            Ok(mut store) => {
                if shutdown.load(Ordering::Acquire) {
                    return Response::error("server shutting down");
                }
                store.set_memo(&provider, &session_id, &memo);
                match db::persist_memo(db, &provider, &session_id, &memo) {
                    Ok(()) => Response::ok(),
                    Err(err) => Response::error(err.to_string()),
                }
            }
            Err(_) => Response::error("store lock poisoned"),
        },
    }
}

fn install_shutdown(
    ctx: &AppContext,
    state: Arc<Mutex<Store>>,
    db: Arc<Database>,
    shutdown: Arc<AtomicBool>,
) -> Result<()> {
    let wake_ctx = ctx.clone();
    ctrlc::set_handler(move || {
        let first = !shutdown.swap(true, Ordering::SeqCst);
        if first && ipc::wake(&wake_ctx) {
            return;
        }
        // If the socket path was unlinked (or a second signal arrived), wake
        // cannot unblock `listener.incoming()`. Persist the shutdown heartbeat
        // under the store lock so no redb write transaction is in flight, clean
        // up, and exit cleanly.
        let _guard = state.lock().map(|mut store| {
            store.heartbeat();
            let _ = db::persist_heartbeats(&db, &store);
            store
        });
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
