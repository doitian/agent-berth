import { createConnection } from "node:net"
import { tmpdir } from "node:os"
import { join } from "node:path"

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
    for (const [key, line] of latest) {
      if (sent.get(key) === line) continue
      try {
        socket.write(line)
        sent.set(key, line)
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
    send(payload) {
      if (closed) return
      const delegator = process.env?.AGENT_BERTH_DELEGATOR
      const body =
        delegator && payload.delegator === undefined
          ? { ...payload, delegator }
          : payload
      const key = String(body.id)
      const line =
        JSON.stringify({ op: "notify", provider: "opencode", payload: body, persistent: true }) +
        "\n"
      if (latest.get(key) === line && sent.get(key) === line) return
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

function fields(event) {
  const data = event?.data
  if (data && typeof data === "object") return data
  const props = event?.properties
  if (props && typeof props === "object") return props
  return {}
}

function eventDirectory(event) {
  const location = event?.location
  if (!location) return ""
  if (typeof location === "string") return location
  return location.directory || ""
}

function sameDir(left, right) {
  const fold = (value) => {
    let text = String(value).replace(/\\/g, "/").replace(/\/+$/, "")
    if (process.platform === "win32") text = text.toLowerCase()
    return text
  }
  return fold(left) === fold(right)
}

export default {
  id: "agent-berth-v2",
  async setup(ctx) {
    const seen = new Set()
    const running = new Set()
    const child = new Set()
    const pending = new Map()
    const names = new Map()
    const sessionDirs = new Map()
    const locating = new Set()
    const queued = []
    const client = createClient()
    const cwd = ctx?.location?.directory || process.cwd()
    // The server loads one plugin instance per location; keep their reports
    // apart so a home-location instance cannot overwrite this one.
    const instance = `${process.pid}:${cwd}`

    function drop(sid) {
      seen.delete(sid)
      running.delete(sid)
      names.delete(sid)
      sessionDirs.delete(sid)
      for (const [id, session] of pending) if (session === sid) pending.delete(id)
    }

    // Sessions created before this plugin loaded never announce their
    // location, so look it up once and gate their events on the result.
    function locate(sid) {
      if (sessionDirs.has(sid) || !ctx?.session?.get) {
        return true
      }
      if (locating.has(sid)) {
        return false
      }
      locating.add(sid)
      const replay = () => {
        locating.delete(sid)
        for (const event of queued.splice(0)) apply(event)
        flush()
      }
      try {
        Promise.resolve(ctx.session.get({ sessionID: sid }))
          .then((result) => {
            const info = result?.data ?? result
            const dir = info?.location?.directory || ""
            sessionDirs.set(sid, dir)
            if (typeof info?.title === "string" && info.title) {
              names.set(sid, info.title)
            }
          })
          .catch(() => sessionDirs.set(sid, ""))
          .finally(replay)
      } catch {
        sessionDirs.set(sid, "")
        replay()
      }
      return false
    }

    function flush() {
      const status = {}
      for (const sid of seen) status[sid] = running.has(sid) ? "busy" : "idle"
      const titles = {}
      for (const sid of seen) {
        const name = names.get(sid)
        if (name) titles[sid] = name
      }
      client.send({
        id: instance,
        pid: process.pid,
        cwd,
        status,
        titles,
        blocking: [...new Set(pending.values())],
      })
    }

    function apply(event) {
      const directory = ctx?.location?.directory
      const eventDir = eventDirectory(event)
      const type = String(event?.type || "")
      const props = fields(event)
      const sid = props.sessionID || props.info?.id
      if (type === "session.deleted" && sid) {
        child.delete(sid)
        drop(sid)
        flush()
        return
      }
      // Execution and streaming events carry no location; remember where
      // each session was created so this instance only tracks its own
      // location's sessions even without a location on the event.
      if (type === "session.created" && sid && eventDir) {
        sessionDirs.set(sid, eventDir)
      }
      let scope = eventDir
      if (!scope && sid && type.startsWith("session.")) {
        if (!locate(sid)) {
          queued.push(event)
          return
        }
        scope = sessionDirs.get(sid)
      }
      if (directory && scope && !sameDir(directory, scope)) return
      const requestID = props.id || props.permissionID || props.requestID
      // Any event for a session of this location proves it is live here;
      // execution started events may predate this plugin load, so streaming
      // and tool events also keep the session tracked and running.
      if (sid && type.startsWith("session.")) {
        seen.add(sid)
        if (
          /^(session\.(step\.|text\.|reasoning\.|tool\.)|session\.inbox\.(enqueued|delivered))/.test(
            type
          )
        ) {
          running.add(sid)
        }
      }
      if (typeof props.info?.title === "string" && props.info.id) {
        names.set(props.info.id, props.info.title)
      }
      if (type === "session.renamed" && sid && typeof props.title === "string") {
        names.set(sid, props.title)
      } else if (type === "session.created" && sid) {
        // Sessions coexist as tabs; a new one does not retire the rest.
        // Closed tabs stop emitting events, so the berth hides them through
        // the tab list its TUI part reports.
        seen.add(sid)
        if (props.info?.parentID || props.parentID) child.add(sid)
      } else if (sid && (type === "session.execution.started" || type === "session.retry.scheduled")) {
        seen.add(sid)
        running.add(sid)
      } else if (sid && (
        type === "session.execution.succeeded" ||
        type === "session.execution.failed" ||
        type === "session.execution.interrupted"
      )) {
        running.delete(sid)
        if (child.has(sid)) drop(sid)
      } else if (sid && requestID && /permission|question/.test(type) && /asked|updated/.test(type)) {
        seen.add(sid)
        pending.set(requestID, sid)
      } else if (requestID && /replied|rejected/.test(type)) {
        pending.delete(requestID)
      }
      flush()
    }

    const controller = new AbortController()
    if (typeof ctx?.event?.subscribe === "function") {
      try {
        let subscription = ctx.event.subscribe({ signal: controller.signal })
        if (subscription && typeof subscription.then === "function") {
          subscription = await subscription
        }
        const watcher = (async () => {
          for await (const event of subscription) apply(event)
        })()
        watcher.catch(() => {})
      } catch {}
    }
    return () => {
      controller.abort()
      client.close()
    }
  },
}
