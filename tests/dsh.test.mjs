import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { test } from "node:test"

// The plugin is a Harness module, so it is evaluated here against a stub
// context: the same file `agent-berth setup` writes, with the module syntax
// the Cordis loader supplies.
const source =
  readFileSync(new URL("../src/providers/hooks/dsh.mjs", import.meta.url), "utf8")
    .replace(/^import .*$/gm, "")
    .replace("import.meta.url", '"file:///dsh/agent-berth/plugin.mjs"')
    .replace("export const name =", "const name =")
    .replace("export function apply(ctx)", "function apply(ctx)") +
  "\nreturn { name, apply }\n"

const session = { id: "session-abc", header: { cwd: "/work" } }

function boot({
  sessions = [],
  statuses = {},
  titles = {},
  archived = [],
  registry = true,
  store,
  desktop = false,
} = {}) {
  const messages = []
  const reports = []
  const sockets = []
  const listeners = new Map()
  const timers = []
  const watchers = []
  let intervals = 0
  let readCount = 0
  let mtimeMs = 1000
  const open = [...sessions]
  const archive = [...archived]
  const stored = store ?? { global: { archivedSessionIds: archive } }

  const createConnection = (target) => {
    const sockListeners = new Map()
    const sock = {
      target,
      destroyed: false,
      unref() {},
      resume() {},
      on(event, fn) {
        if (!sockListeners.has(event)) sockListeners.set(event, [])
        sockListeners.get(event).push(fn)
        if (event === "connect" && !this.destroyed) fn()
      },
      emit(event, ...args) {
        for (const fn of sockListeners.get(event) ?? []) fn(...args)
      },
      write(chunk) {
        for (const line of String(chunk).split("\n").filter(Boolean)) {
          const msg = JSON.parse(line)
          messages.push(msg)
          reports.push(msg.payload)
        }
      },
      destroy() {
        this.destroyed = true
      },
    }
    sockets.push(sock)
    return sock
  }

  let cleanup
  const plugin = new Function(
    "readFileSync",
    "statSync",
    "watch",
    "createConnection",
    "tmpdir",
    "dirname",
    "join",
    "fileURLToPath",
    "setInterval",
    "clearInterval",
    "setTimeout",
    "clearTimeout",
    "process",
    `"use strict";\n${source}`,
  )(
    (path) => {
      readCount += 1
      if (store === null) throw Object.assign(new Error("no archive set"), { code: "ENOENT" })
      if (String(path).replace(/\\/g, "/").endsWith("storages/workspace.json") === false) {
        throw Object.assign(new Error("unexpected read"), { code: "ENOENT" })
      }
      return JSON.stringify(stored)
    },
    (path) => {
      if (store === null) throw Object.assign(new Error("no archive set"), { code: "ENOENT" })
      if (String(path).replace(/\\/g, "/").endsWith("storages/workspace.json") === false) {
        throw Object.assign(new Error("unexpected stat"), { code: "ENOENT" })
      }
      const text = JSON.stringify(stored)
      return { mtimeMs, size: Buffer.byteLength(text) }
    },
    (dir, _opts, cb) => {
      const w = {
        dir,
        closed: false,
        cb,
        on() {},
        close() {
          this.closed = true
        },
      }
      watchers.push(w)
      return w
    },
    createConnection,
    () => "/tmp",
    (p) => String(p).replace(/\/[^/]+$/, ""),
    (...parts) => parts.join("/"),
    (url) => new URL(url).pathname,
    () => {
      intervals += 1
      return { unref() {} }
    },
    () => {},
    (callback) => {
      const token = { callback, cleared: false, unref() {} }
      timers.push(token)
      return token
    },
    (token) => {
      if (token) token.cleared = true
    },
    { pid: 4242, platform: "darwin", type: desktop ? "browser" : undefined, env: {} },
  )
  plugin.apply({
    on(name, listener) {
      if (!listeners.has(name)) listeners.set(name, [])
      listeners.get(name).push(listener)
    },
    effect(effect) {
      cleanup = effect()
    },
    get(name) {
      if (name === "sessions") return { list: () => open }
      if (name === "agents") {
        return { get: (id) => (statuses[id] ? { status: statuses[id] } : undefined) }
      }
      if (name === "sessionProjections") {
        return { stateOf: (target) => ({ title: titles[target.id] }) }
      }
      if (name === "workspaceRegistry" && registry) {
        return { archivedSessionIds: archive }
      }
      return undefined
    },
  })
  const pending = () => {
    while (timers.length) {
      const next = timers.shift()
      if (!next.cleared) next.callback()
    }
  }
  const notifyWorkspaceChange = () => {
    mtimeMs += 10
    for (const w of watchers) {
      if (!w.closed) w.cb("change", "workspace.json")
    }
    pending()
  }
  return {
    messages,
    reports,
    sockets,
    watchers,
    get intervalCount() {
      return intervals
    },
    get readCount() {
      return readCount
    },
    flushInitial: () => pending(),
    notifyWorkspaceChange,
    archive: (target = session) => {
      stored.global.archivedSessionIds.push(target.id)
    },
    unarchive: (target = session) => {
      const ids = stored.global.archivedSessionIds
      ids.splice(ids.indexOf(target.id), 1)
    },
    openSession(target) {
      open.push(target)
      for (const listener of listeners.get("session/created") ?? []) listener(target)
      pending()
    },
    emit(type, target = session, data = {}) {
      for (const listener of listeners.get("session/event") ?? []) {
        listener(target, { type, data })
      }
      pending()
    },
    dispose(target = session) {
      open.splice(open.indexOf(target), 1)
      for (const listener of listeners.get("session/disposed") ?? []) listener(target)
      pending()
    },
    shutdown() {
      cleanup?.()
    },
  }
}

test("uses zero intervals and a single persistent socket", () => {
  const app = boot({ sessions: [session] })
  app.flushInitial()
  assert.equal(app.intervalCount, 0)
  assert.equal(app.sockets.length, 1)
  assert.equal(app.messages[0].op, "notify")
  assert.equal(app.messages[0].provider, "dsh")
  assert.equal(app.messages[0].persistent, true)

  // Re-triggering without state changes transmits nothing.
  const count = app.reports.length
  app.notifyWorkspaceChange()
  assert.equal(app.reports.length, count)

  app.shutdown()
  assert.equal(app.sockets[0].destroyed, true)
  assert.ok(app.watchers.every((w) => w.closed))
})

test("does not re-read workspace.json when mtime and size are unchanged", () => {
  const app = boot({ sessions: [session], registry: false })
  app.flushInitial()
  assert.equal(app.readCount, 1)

  // Unchanged workspace.json on subsequent events hits stat cache.
  app.emit("turn/start", session, { turn: 1 })
  app.emit("turn/end", session, { turn: 1 })
  assert.equal(app.readCount, 1)

  // Changing workspace.json triggers a fresh read.
  app.archive()
  app.notifyWorkspaceChange()
  assert.equal(app.readCount, 2)
  assert.deepEqual(app.reports.at(-1).status, {})
})

test("a turn reports busy and then idle", () => {
  const app = boot()
  app.emit("turn/start", session, { turn: 1 })
  assert.deepEqual(app.reports.at(-1).status, { [session.id]: "busy" })
  app.emit("turn/end", session, { turn: 1 })
  assert.deepEqual(app.reports.at(-1).status, { [session.id]: "idle" })
})

test("an approval blocks the session until it is answered", () => {
  const app = boot()
  app.emit("turn/start", session, { turn: 1 })
  app.emit("approval/asked", session, { id: "req-1" })
  assert.deepEqual(app.reports.at(-1).blocking, [session.id])
  app.emit("approval/decided", session, { id: "req-1" })
  assert.deepEqual(app.reports.at(-1).blocking, [])
})

test("the turn end clears an approval left unanswered", () => {
  const app = boot()
  app.emit("turn/start", session, { turn: 1 })
  app.emit("approval/asked", session, { id: "req-1" })
  app.emit("turn/end", session, { turn: 1 })
  assert.deepEqual(app.reports.at(-1).blocking, [])
})

test("a title event is forwarded and the working directory follows the session", () => {
  const app = boot()
  app.emit("session/title", session, { title: "Fix the parser" })
  assert.equal(app.reports.at(-1).titles[session.id], "Fix the parser")
  assert.equal(app.reports.at(-1).cwd, "/work")
})

test("sessions open before the plugin loaded are reported on initial flush", () => {
  const app = boot({ sessions: [session], statuses: { [session.id]: "running" } })
  app.flushInitial()
  assert.deepEqual(app.reports.at(-1).status, { [session.id]: "busy" })
  assert.equal(app.reports.at(-1).cwd, "/work")
})

test("a session open before the plugin loaded keeps its title", () => {
  const app = boot({
    sessions: [session],
    titles: { [session.id]: "Fix the parser" },
  })
  app.flushInitial()
  assert.equal(app.reports.at(-1).titles[session.id], "Fix the parser")
})

test("a session without a title reports none", () => {
  const app = boot({ sessions: [session] })
  app.flushInitial()
  assert.deepEqual(app.reports.at(-1).titles, {})
})

test("only the desktop app's sessions say they are desktop sessions", () => {
  const app = boot({ sessions: [session], desktop: true })
  app.flushInitial()
  assert.equal(app.reports.at(-1).source, "desktop")

  const cli = boot({ sessions: [session] })
  cli.flushInitial()
  assert.equal(cli.reports.at(-1).source, undefined)
})

test("events that do not change status report nothing", () => {
  const app = boot({ sessions: [session] })
  app.flushInitial()
  const before = app.reports.length
  app.emit("tool/call", session, { id: "call-1" })
  assert.equal(app.reports.length, before)
})

test("a disposed session's row is cleared and then stops being reported", () => {
  const app = boot({ sessions: [session] })
  app.flushInitial()
  app.dispose(session)
  assert.deepEqual(app.reports.at(-1).status, {})
  assert.equal(app.reports.at(-1).id, session.id)
  const cleared = app.reports.length
  app.notifyWorkspaceChange()
  assert.equal(app.reports.length, cleared)
})

test("an archived session open at startup gets one clear and nothing else", () => {
  const app = boot({ sessions: [session], archived: [session.id] })
  app.flushInitial()
  assert.deepEqual(
    app.reports.map((report) => report.status),
    [{}],
  )
  const cleared = app.reports.length
  app.notifyWorkspaceChange()
  assert.equal(app.reports.length, cleared)
})

test("archiving clears the row instead of leaving it idle", () => {
  const app = boot({ sessions: [session] })
  app.flushInitial()
  assert.deepEqual(app.reports.at(-1).status, { [session.id]: "idle" })
  app.archive()
  app.notifyWorkspaceChange()
  assert.deepEqual(app.reports.at(-1).status, {})
  const cleared = app.reports.length
  app.notifyWorkspaceChange()
  assert.equal(app.reports.length, cleared)
})

test("the turn end that archiving stops clears the row instead of leaving it idle", () => {
  const app = boot({ sessions: [session] })
  app.emit("turn/start", session, { turn: 1 })
  app.archive()
  app.emit("turn/end", session, { turn: 1 })
  assert.deepEqual(app.reports.at(-1).status, {})
  const cleared = app.reports.length
  app.notifyWorkspaceChange()
  assert.equal(app.reports.length, cleared)
})

test("an archived session that is running is still reported", () => {
  const app = boot({
    sessions: [session],
    statuses: { [session.id]: "running" },
    archived: [session.id],
  })
  app.flushInitial()
  assert.deepEqual(app.reports.at(-1).status, { [session.id]: "busy" })
})

test("a turn on an archived session is reported until it ends", () => {
  const app = boot({ sessions: [session], archived: [session.id] })
  app.flushInitial()
  app.emit("turn/start", session, { turn: 1 })
  assert.deepEqual(app.reports.at(-1).status, { [session.id]: "busy" })
  app.emit("turn/end", session, { turn: 1 })
  assert.deepEqual(app.reports.at(-1).status, {})
})

test("an archived session waiting on approval is reported", () => {
  const app = boot({ sessions: [session], archived: [session.id] })
  app.emit("approval/asked", session, { id: "req-1" })
  assert.deepEqual(app.reports.at(-1).blocking, [session.id])
  assert.deepEqual(app.reports.at(-1).status, { [session.id]: "idle" })
  app.emit("approval/decided", session, { id: "req-1" })
  assert.deepEqual(app.reports.at(-1).status, {})
})

test("unarchiving reports the session again", () => {
  const app = boot({ sessions: [session], archived: [session.id] })
  app.flushInitial()
  app.unarchive()
  app.notifyWorkspaceChange()
  assert.deepEqual(app.reports.at(-1).status, { [session.id]: "idle" })
})

test("a terminal profile reads the archive set the app writes", () => {
  const app = boot({ sessions: [session], registry: false, archived: [session.id] })
  app.flushInitial()
  assert.deepEqual(
    app.reports.map((report) => report.status),
    [{}],
  )
})

test("archiving from the app clears a terminal session's row", () => {
  const app = boot({ sessions: [session], registry: false })
  app.flushInitial()
  assert.deepEqual(app.reports.at(-1).status, { [session.id]: "idle" })
  app.archive()
  app.notifyWorkspaceChange()
  assert.deepEqual(app.reports.at(-1).status, {})
  const cleared = app.reports.length
  app.notifyWorkspaceChange()
  assert.equal(app.reports.length, cleared)
})

test("an unreadable archive set hides nothing", () => {
  const app = boot({ sessions: [session], registry: false, store: null })
  app.flushInitial()
  assert.deepEqual(app.reports.at(-1).status, { [session.id]: "idle" })
})

test("rows an earlier process left for archived sessions are cleared over the single socket", () => {
  const ids = Array.from({ length: 40 }, (_, index) => `session-${index}`)
  const app = boot({ archived: ids })
  app.flushInitial()
  assert.equal(app.sockets.length, 1)
  assert.equal(app.reports.length, 40)
  const cleared = app.reports.length
  app.notifyWorkspaceChange()
  assert.equal(app.reports.length, cleared)
})

test("sessions opened after plugin load are reported via lifecycle or first event", () => {
  const app = boot({ sessions: [session] })
  app.flushInitial()
  assert.deepEqual(app.reports.at(-1).status, { [session.id]: "idle" })

  const later = { id: "session-later", header: { cwd: "/work2" } }
  app.openSession(later)
  assert.deepEqual(app.reports.at(-1).status, { [later.id]: "idle" })
  assert.equal(app.reports.at(-1).cwd, "/work2")

  const viaEvent = { id: "session-event-only", header: { cwd: "/work3" } }
  app.emit("system/message", viaEvent, {})
  assert.deepEqual(app.reports.at(-1).status, { [viaEvent.id]: "idle" })
  assert.equal(app.reports.at(-1).cwd, "/work3")

  // Subsequent non-reported events on an already-tracked session still send nothing.
  const count = app.reports.length
  app.emit("tool/call", viaEvent, { id: "call-2" })
  assert.equal(app.reports.length, count)
})
