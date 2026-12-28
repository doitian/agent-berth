import { readFileSync, statSync, watch } from "node:fs"
import { createConnection } from "node:net"
import { tmpdir } from "node:os"
import { dirname, join } from "node:path"
import { fileURLToPath } from "node:url"

// The json storage domain holding the archive set, beside this plugin's
// directory in `$DSH_HOME`.
const STORE_PATH = fileURLToPath(new URL("../storages/workspace.json", import.meta.url))
const STORE_DIR = dirname(STORE_PATH)

// The last archive set read from the store, so a torn read keeps it, and its
// stat metadata so unchanged files are not re-read or re-parsed.
let lastStored = new Set()
let cachedStat

function endpoint() {
  const override = process.env.AGENT_BERTH_SOCK
  if (process.platform === "win32") {
    const pipe = override || "agent-berth"
    return pipe.startsWith("\\\\.\\pipe\\") ? pipe : `\\\\.\\pipe\\${pipe}`
  }
  if (override) return override
  return join(process.env.XDG_RUNTIME_DIR || tmpdir(), "agent-berth.sock")
}

function createClient() {
  const latest = new Map()
  const sent = new Map()
  const transient = new Set()
  let socket
  let connected = false
  let closed = false
  let retryTimer
  let backoff = 250

  function scheduleReconnect() {
    if (closed || retryTimer !== undefined || latest.size === 0) return
    retryTimer = setTimeout(() => {
      retryTimer = undefined
      connect()
    }, backoff)
    retryTimer.unref?.()
    backoff = Math.min(backoff * 2, 30000)
  }

  function flushSocket() {
    if (!connected || !socket) return
    for (const [key, line] of [...latest]) {
      if (sent.get(key) === line) continue
      try {
        socket.write(line)
        sent.set(key, line)
        if (transient.delete(key)) {
          latest.delete(key)
          sent.delete(key)
        }
      } catch {
        break
      }
    }
  }

  function connect() {
    if (closed || socket) return
    if (retryTimer !== undefined) {
      clearTimeout(retryTimer)
      retryTimer = undefined
    }
    try {
      const conn = createConnection(endpoint())
      socket = conn
      conn.unref?.()
      conn.on("data", () => {})
      conn.resume?.()
      conn.on("connect", () => {
        if (socket !== conn) return
        connected = true
        backoff = 250
        flushSocket()
      })
      conn.on("error", () => {})
      conn.on("close", () => {
        if (socket !== conn) return
        socket = undefined
        connected = false
        sent.clear()
        scheduleReconnect()
      })
    } catch {
      socket = undefined
      connected = false
      scheduleReconnect()
    }
  }

  return {
    send(payload, { once = false } = {}) {
      if (closed) return
      const delegator = process.env?.AGENT_BERTH_DELEGATOR
      const body =
        delegator && payload.delegator === undefined
          ? { ...payload, delegator }
          : payload
      const key = String(body.id)
      const line =
        JSON.stringify({ op: "notify", provider: "dsh", payload: body, persistent: true }) + "\n"
      if (once) transient.add(key)
      else transient.delete(key)
      if (!once && latest.get(key) === line && sent.get(key) === line) return
      latest.set(key, line)
      if (connected) flushSocket()
      else connect()
    },
    close() {
      closed = true
      if (retryTimer !== undefined) {
        clearTimeout(retryTimer)
        retryTimer = undefined
      }
      if (socket) {
        const conn = socket
        const wasConnected = connected
        socket = undefined
        connected = false
        if (wasConnected && typeof conn.end === "function") conn.end()
        else conn.destroy?.()
      }
    },
  }
}

// Written by `agent-berth setup` into $DSH_HOME and inserted by a row in
// $DSH_HOME/cordis.patch.yml, so every booted profile reports its sessions.
// Each session is reported under its own id, because sessions of one app can
// live in different working directories and a snapshot carries one cwd.

export const name = "agent-berth"

const DEBOUNCE_MS = 100

// The events that change what berth shows; a session/event for anything else
// is not worth reading the archive set for.
const REPORTED = new Set([
  "turn/start",
  "turn/end",
  "approval/asked",
  "approval/decided",
  "session/title",
])

export function apply(ctx) {
  // session id -> { busy, blocked: Set<request id>, title, cwd }
  const sessions = new Map()
  // Archived ids whose idle row was already cleared, so a clear is reported
  // once instead of repeatedly. A session that is reported again, including an
  // archived one that is running or waiting, leaves the set.
  const cleared = new Set()
  // The app boots its profile in the Electron main process, which is what
  // separates a desktop session from one a terminal booted.
  const desktop = process.type === "browser" || process.env?.DSH_PROFILE === "desktop"
  const client = createClient()
  let debounce
  let storeWatcher
  let parentWatcher

  function entry(id, session) {
    let state = sessions.get(id)
    if (state === undefined) {
      state = { busy: false, blocked: new Set(), title: title(session), cwd: cwd(session) }
      sessions.set(id, state)
    } else if (!state.cwd) {
      state.cwd = cwd(session)
    }
    return state
  }

  function cwd(session) {
    const cwd = session?.header?.cwd
    return typeof cwd === "string" ? cwd : ""
  }

  // A session that was already open when the plugin loaded has been titled
  // before its first `session/title` event. The projection is optional, so a
  // profile without the title plugin seeds nothing.
  function title(session) {
    try {
      const state = ctx.get?.("sessionProjections")?.stateOf?.(session, "title")
      return typeof state?.title === "string" ? state.title : ""
    } catch {
      return ""
    }
  }

  function schedule() {
    if (debounce !== undefined) return
    debounce = setTimeout(() => {
      debounce = undefined
      flush()
    }, DEBOUNCE_MS)
    debounce.unref?.()
  }

  // Archived sessions stay open and keep their place in the session store — the
  // archive set is durable workspace state, not a session lifecycle event — so
  // nothing disposes them. Read it on events and fs changes to mirror the app.
  // Only the profiles with the workspace UI load that registry, so a terminal
  // profile reads the same set from the storage domain every profile shares.
  function archive() {
    let ids
    try {
      ids = ctx.get?.("workspaceRegistry")?.archivedSessionIds
    } catch {
      ids = undefined
    }
    return new Set(Array.isArray(ids) ? ids : stored())
  }

  function stored() {
    let meta
    try {
      meta = statSync(STORE_PATH)
    } catch (err) {
      if (err?.code === "ENOENT") {
        cachedStat = undefined
        lastStored = new Set()
        return []
      }
      return [...lastStored]
    }
    if (
      cachedStat !== undefined &&
      cachedStat.mtimeMs === meta.mtimeMs &&
      cachedStat.size === meta.size
    ) {
      return [...lastStored]
    }
    try {
      const state = JSON.parse(readFileSync(STORE_PATH, "utf8"))
      const ids = Array.isArray(state?.global?.archivedSessionIds)
        ? state.global.archivedSessionIds
        : []
      lastStored = new Set(ids)
      cachedStat = { mtimeMs: meta.mtimeMs, size: meta.size }
      return ids
    } catch {
      // A write from the app can be caught mid-flight; keep the last set read
      // whole without updating cachedStat so the finished write is read next.
      return [...lastStored]
    }
  }

  function live(state) {
    return !!state && (state.busy || state.blocked.size > 0)
  }

  // Sessions that were already live when the plugin loaded, and ones that have
  // not reported an event since, still need a first report. An archived
  // session is one of them only while it is running or waiting.
  function sync(hidden) {
    for (const session of ctx.get?.("sessions")?.list?.() ?? []) {
      const id = session.id
      const running = ctx.get?.("agents")?.get?.(id)?.status === "running"
      const state = sessions.get(id)
      if (hidden.has(id) && !running && !(state?.blocked.size > 0)) continue
      cleared.delete(id)
      if (state !== undefined) {
        if (running) state.busy = true
        continue
      }
      const created = entry(id, session)
      created.busy = running
    }
  }

  function flush() {
    const hidden = archive()
    // An archived session that has gone idle is not reported; the row it had
    // is cleared by `clearRows` below. One that is running or waiting stays.
    for (const id of [...sessions.keys()]) {
      if (hidden.has(id) && !live(sessions.get(id))) sessions.delete(id)
    }
    sync(hidden)
    for (const [id, state] of sessions) report(id, state)
    clearRows(hidden)
  }

  // Clear every archived session not currently running or waiting, once.
  function clearRows(hidden) {
    for (const id of hidden) {
      if (cleared.has(id) || sessions.has(id)) continue
      cleared.add(id)
      report(id)
    }
  }

  // Without a state the report clears the session, which is how an archived
  // session's row goes away.
  function report(id, state) {
    client.send(
      {
        id,
        pid: process.pid,
        ...(state === undefined
          ? { status: {} }
          : {
              cwd: state.cwd,
              status: { [id]: state.busy ? "busy" : "idle" },
              titles: state.title ? { [id]: state.title } : {},
              blocking: state.blocked.size > 0 ? [id] : [],
            }),
        ...(desktop ? { source: "desktop" } : {}),
      },
      { once: state === undefined },
    )
  }

  function watchStore() {
    if (storeWatcher) return
    try {
      storeWatcher = watch(STORE_DIR, { persistent: false }, (_event, filename) => {
        if (!filename || String(filename) === "workspace.json") schedule()
      })
      storeWatcher.on?.("error", () => {})
      if (parentWatcher) {
        parentWatcher.close?.()
        parentWatcher = undefined
      }
    } catch {
      if (parentWatcher) return
      try {
        parentWatcher = watch(dirname(STORE_DIR), { persistent: false }, (_event, filename) => {
          if (!filename || String(filename) === "storages") {
            watchStore()
            schedule()
          }
        })
        parentWatcher.on?.("error", () => {})
      } catch {}
    }
  }

  ctx.on("session/event", (session, event) => {
    const id = session?.id
    if (typeof id !== "string" || !id) return
    // A session opened or restored after plugin load needs its first report
    // even if its initial event is not in REPORTED.
    if (!sessions.has(id) && !cleared.has(id) && !REPORTED.has(event?.type)) {
      if (!archive().has(id)) {
        entry(id, session)
        schedule()
      }
      return
    }
    if (!REPORTED.has(event?.type)) return
    const data = event?.data ?? {}
    const state = entry(id, session)
    switch (event?.type) {
      case "turn/start":
        state.busy = true
        break
      case "turn/end":
        state.busy = false
        state.blocked.clear()
        break
      case "approval/asked":
        // A permission prompt or a question is waiting on the user.
        state.blocked.add(String(data.id ?? ""))
        break
      case "approval/decided":
        state.blocked.delete(String(data.id ?? ""))
        break
      case "session/title":
        if (typeof data.title === "string" && data.title) state.title = data.title
        break
      default:
        return
    }
    // An archived session stays out of the list once it is idle. A turn or an
    // approval still shows, and the turn end that archiving stops clears the
    // row instead of leaving it idle.
    if (archive().has(id) && !live(state)) {
      sessions.delete(id)
      if (!cleared.has(id)) {
        cleared.add(id)
        report(id)
      }
      return
    }
    cleared.delete(id)
    schedule()
  })

  ctx.on("session/disposed", (session) => {
    const id = session?.id
    if (typeof id !== "string" || !id) return
    if (!sessions.delete(id)) return
    report(id)
  })

  for (const eventName of [
    "session/created",
    "session/opened",
    "session/loaded",
    "session/restored",
  ]) {
    ctx.on(eventName, () => schedule())
  }

  watchStore()
  schedule()

  ctx.effect(() => () => {
    storeWatcher?.close?.()
    parentWatcher?.close?.()
    if (debounce !== undefined) clearTimeout(debounce)
    client.close()
  }, "agent-berth session reporting")
}
