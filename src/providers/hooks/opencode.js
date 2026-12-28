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

export default () => {
  const seen = new Set()
  const running = new Set()
  const child = new Set()
  const pending = new Map()
  const names = new Map()
  const client = createClient()

  function drop(sid) {
    seen.delete(sid)
    running.delete(sid)
    child.delete(sid)
    names.delete(sid)
    for (const [id, session] of pending) if (session === sid) pending.delete(id)
  }

  function prune(keep) {
    const blocked = new Set(pending.values())
    for (const sid of [...seen]) {
      if (sid === keep || running.has(sid) || blocked.has(sid)) continue
      drop(sid)
    }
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
      id: String(process.pid),
      pid: process.pid,
      cwd: process.cwd(),
      status,
      titles,
      blocking: [...new Set(pending.values())],
    })
  }

  function apply(event) {
    const type = String(event?.type || "")
    const props = event?.properties || {}
    const sid = props.sessionID || props.info?.id
    const requestID = props.id || props.permissionID || props.requestID
    if (typeof props.info?.title === "string" && props.info.id) {
      names.set(props.info.id, props.info.title)
    }
    if (type === "session.created" && sid) {
      if (props.info?.parentID) child.add(sid)
      else prune(sid)
    } else if (type === "tui.session.select" && sid) {
      prune(sid)
    } else if (type === "tui.command.execute" && props.command === "session.new") {
      prune()
    } else if (type === "session.status" && sid) {
      const kind = props.status?.type
      if (kind === "busy" || kind === "retry") {
        seen.add(sid)
        running.add(sid)
      } else {
        running.delete(sid)
        if (child.has(sid)) drop(sid)
        else if (seen.has(sid)) prune(sid)
      }
    } else if (type === "session.idle" && sid) {
      running.delete(sid)
      if (child.has(sid)) drop(sid)
      else if (seen.has(sid)) prune(sid)
    } else if (type === "session.deleted" && sid) {
      drop(sid)
    } else if (sid && requestID && /permission|question/.test(type) && /asked|updated/.test(type)) {
      seen.add(sid)
      pending.set(requestID, sid)
    } else if (requestID && /replied|rejected/.test(type)) {
      pending.delete(requestID)
    }
    flush()
  }

  return {
    event: ({ event }) => apply(event),
  }
}
