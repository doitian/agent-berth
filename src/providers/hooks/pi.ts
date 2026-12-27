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
        JSON.stringify({ op: "notify", provider: "pi", payload: body, persistent: true }) + "\n"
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

export default function (pi) {
  const seen = new Set()
  const running = new Set()
  const pending = new Set()
  const names = new Map()
  const client = createClient()

  function sid(ctx) {
    const id = ctx.sessionManager.getSessionId()
    if (typeof id === "string" && id) return id
    const file = ctx.sessionManager.getSessionFile()
    if (typeof file === "string" && file) return file
    return String(process.pid)
  }

  function prune(keep) {
    for (const id of [...seen]) {
      if (id === keep || running.has(id) || pending.has(id)) continue
      seen.delete(id)
      names.delete(id)
    }
  }

  function firstMessage(ctx) {
    for (const entry of ctx.sessionManager.getEntries?.() ?? []) {
      if (entry?.message?.role !== "user") continue
      return messageText(entry.message)
    }
    return ""
  }

  function remember(ctx, prompt) {
    const id = sid(ctx)
    const name = pi.getSessionName?.()
    if (typeof name === "string" && name) {
      names.set(id, name)
      return
    }
    if (names.has(id)) return
    const text = String(prompt ?? firstMessage(ctx)).replace(/\s+/g, " ").trim()
    if (text) names.set(id, text)
  }

  function messageText(message) {
    const content = message?.content
    if (typeof content === "string") return content
    if (!Array.isArray(content)) return ""
    return content
      .filter((block) => block?.type === "text")
      .map((block) => block.text)
      .join(" ")
  }

  function flush() {
    const status = {}
    for (const id of seen) status[id] = running.has(id) ? "busy" : "idle"
    const titles = {}
    for (const id of seen) {
      const name = names.get(id)
      if (name) titles[id] = name
    }
    client.send({
      id: String(process.pid),
      pid: process.pid,
      cwd: process.cwd(),
      status,
      titles,
      blocking: [...pending],
    })
  }

  pi.on("session_start", async (event, ctx) => {
    const id = sid(ctx)
    if (event.reason === "new" || event.reason === "resume" || event.reason === "fork") {
      prune(id)
    }
    if (!ctx.isIdle()) {
      seen.add(id)
      running.add(id)
    }
    remember(ctx)
    flush()
  })

  pi.on("before_agent_start", async (event, ctx) => {
    remember(ctx, event.prompt)
  })

  pi.on("agent_start", async (_event, ctx) => {
    const id = sid(ctx)
    seen.add(id)
    running.add(id)
    remember(ctx)
    flush()
  })

  pi.on("agent_settled", async (_event, ctx) => {
    const id = sid(ctx)
    running.delete(id)
    if (seen.has(id)) prune(id)
    remember(ctx)
    flush()
  })

  pi.on("ui_prompt_start", async (_event, ctx) => {
    const id = sid(ctx)
    seen.add(id)
    pending.add(id)
    remember(ctx)
    flush()
  })

  pi.on("ui_prompt_end", async (_event, ctx) => {
    pending.delete(sid(ctx))
    flush()
  })

  pi.on("session_shutdown", async () => {
    client.close()
  })

  pi.on("session_info_changed", async (_event, ctx) => {
    const id = sid(ctx)
    const name = pi.getSessionName?.()
    if (typeof name === "string" && name) names.set(id, name)
    else names.delete(id)
    remember(ctx)
    flush()
  })
}
