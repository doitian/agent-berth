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

function front(context) {
  const route = context?.ui?.router?.current?.()
  if (route?.type === "session" && route.sessionID) return route.sessionID
  const tabs = context?.ui?.tabs?.enabled?.() ? (context.ui.tabs.list?.() ?? []) : []
  const active = tabs.find((tab) => tab.active)
  return active?.sessionID || null
}

function tabIds(context) {
  const tabs = context?.ui?.tabs?.enabled?.() ? (context.ui.tabs.list?.() ?? []) : []
  const ids = new Set(
    tabs.map((tab) => tab.sessionID).filter((sid) => typeof sid === "string")
  )
  const route = context?.ui?.router?.current?.()
  if (route?.type === "session" && route.sessionID) ids.add(route.sessionID)
  return [...ids]
}

export default {
  id: "agent-berth-v2-tui",
  setup(context) {
    const cwd = context?.location?.directory || process.cwd()
    const client = createClient()
    let lastKey

    function flush() {
      const currentFront = front(context)
      const tabs = tabIds(context)
      const key = JSON.stringify({ front: currentFront, tabs })
      if (key === lastKey) return
      lastKey = key
      client.send({
        id: String(process.pid),
        pid: process.pid,
        cwd,
        status: {},
        front: currentFront,
        tabs,
      })
    }

    const controller = new AbortController()
    if (typeof context?.event?.subscribe === "function") {
      try {
        Promise.resolve(context.event.subscribe({ signal: controller.signal }))
          .then(async (subscription) => {
            if (!subscription || typeof subscription[Symbol.asyncIterator] !== "function") return
            for await (const _event of subscription) flush()
          })
          .catch(() => {})
      } catch {}
    }

    flush()
    // OpenCode 2's TUI context exposes getters without a tab-change hook;
    // diffing them in-memory avoids any IPC traffic while {front, tabs} stays unchanged.
    const poll = setInterval(flush, 1000)
    poll.unref?.()
    return () => {
      controller.abort()
      clearInterval(poll)
      client.close()
    }
  },
}
