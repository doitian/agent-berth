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
        JSON.stringify({ op: "notify", provider: "omp", payload: body, persistent: true }) + "\n"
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
  const blockers = new Map()
  const names = new Map()
  const named = new Set()
  const prompts = new Map()
  const client = createClient()
  let mainCtx

  function isMain(ctx) {
    return !ctx?.agent || ctx.agent.kind === "main"
  }

  function sid(ctx) {
    const id = ctx?.sessionManager?.getSessionId?.()
    if (typeof id === "string" && id) return id
    const file = ctx?.sessionManager?.getSessionFile?.()
    if (typeof file === "string" && file) return file
    return String(process.pid)
  }

  function isBlocked(id) {
    const open = blockers.get(id)
    return Boolean(open && open.size > 0)
  }

  function block(ctx, key, sessionId) {
    if (!key) return
    const id = typeof sessionId === "string" && sessionId ? sessionId : sid(ctx)
    seen.add(id)
    let open = blockers.get(id)
    if (!open) {
      open = new Set()
      blockers.set(id, open)
    }
    open.add(key)
  }

  function unblock(key) {
    if (!key) return false
    let changed = false
    for (const [id, open] of blockers) {
      if (open.delete(key)) {
        changed = true
        if (open.size === 0) blockers.delete(id)
      }
    }
    return changed
  }

  function prune(keep) {
    for (const id of [...seen]) {
      if (id === keep || running.has(id) || isBlocked(id)) continue
      seen.delete(id)
      names.delete(id)
      named.delete(id)
      prompts.delete(id)
    }
  }

  function firstMessage(ctx) {
    for (const entry of ctx?.sessionManager?.getEntries?.() ?? []) {
      if (entry?.message?.role !== "user") continue
      return messageText(entry.message)
    }
    return ""
  }

  function messageText(message) {
    const content = message?.content
    if (typeof content === "string") return content
    if (!Array.isArray(content)) return ""
    return content
      .filter((part) => part?.type === "text")
      .map((part) => part.text)
      .join(" ")
  }

  function remember(ctx, prompt) {
    const id = sid(ctx)
    if (typeof prompt === "string") {
      const normalized = prompt.replace(/\s+/g, " ").trim()
      if (normalized && !prompts.has(id)) prompts.set(id, normalized)
    }
    const rawName = pi.getSessionName?.()
    const name = typeof rawName === "string" ? rawName.trim() : ""
    if (name) {
      names.set(id, name)
      named.add(id)
      return
    }
    if (named.delete(id)) names.delete(id)
    if (names.has(id)) return
    const fallback = prompts.get(id) || String(firstMessage(ctx)).replace(/\s+/g, " ").trim()
    if (fallback) names.set(id, fallback)
  }

  function flush() {
    if (mainCtx) remember(mainCtx)
    const status = {}
    for (const id of seen) status[id] = running.has(id) ? "busy" : "idle"
    const titles = {}
    for (const id of seen) {
      const name = names.get(id)
      if (name) titles[id] = name
    }
    const blocking = []
    for (const [id, open] of blockers) {
      if (open.size > 0 && seen.has(id)) blocking.push(id)
    }
    client.send({
      id: String(process.pid),
      pid: process.pid,
      cwd: mainCtx?.cwd || process.cwd(),
      status,
      titles,
      blocking,
    })
  }

  function enterSession(ctx, shouldPrune) {
    const id = sid(ctx)
    if (mainCtx) {
      const previous = sid(mainCtx)
      if (previous !== id) blockers.delete(previous)
    }
    mainCtx = ctx
    if (shouldPrune) {
      for (const other of [...seen, ...blockers.keys()]) {
        if (other !== id) {
          running.delete(other)
          blockers.delete(other)
        }
      }
      prune(id)
    }
    if (ctx.isIdle?.() === false) {
      seen.add(id)
      running.add(id)
    }
    remember(ctx)
    flush()
  }

  pi.on("session_start", async (event, ctx) => {
    if (!isMain(ctx)) return
    const shouldPrune =
      event?.reason === "new" || event?.reason === "resume" || event?.reason === "fork"
    enterSession(ctx, shouldPrune)
  })

  pi.on("session_switch", async (event, ctx) => {
    if (!isMain(ctx)) return
    const shouldPrune =
      event?.reason === "new" || event?.reason === "resume" || event?.reason === "fork"
    enterSession(ctx, shouldPrune)
  })

  pi.on("session_branch", async (event, ctx) => {
    if (!isMain(ctx)) return
    enterSession(ctx, event?.reason === "fork")
  })

  pi.on("before_agent_start", async (event, ctx) => {
    if (!isMain(ctx)) return
    mainCtx = ctx
    remember(ctx, event?.prompt)
  })

  pi.on("agent_start", async (_event, ctx) => {
    if (!isMain(ctx)) return
    mainCtx = ctx
    const id = sid(ctx)
    seen.add(id)
    running.add(id)
    remember(ctx)
    flush()
  })

  pi.on("agent_end", async (event, ctx) => {
    if (!isMain(ctx)) return
    mainCtx = ctx
    if (event?.willContinue) return
    const id = sid(ctx)
    running.delete(id)
    blockers.delete(id)
    if (seen.has(id)) prune(id)
    remember(ctx)
    flush()
  })

  pi.on("tool_approval_requested", async (event, ctx) => {
    if (!isMain(ctx) || !event?.approvalId) return
    mainCtx = ctx
    block(ctx, `approval:${event.approvalId}`, event.sessionId)
    remember(ctx)
    flush()
  })

  pi.on("tool_approval_resolved", async (event, ctx) => {
    if (!isMain(ctx) || !event?.approvalId) return
    mainCtx = ctx
    if (unblock(`approval:${event.approvalId}`)) flush()
  })

  pi.on("plan_review_requested", async (event, ctx) => {
    if (!isMain(ctx) || !event?.reviewId) return
    mainCtx = ctx
    block(ctx, `review:${event.reviewId}`, event.sessionId)
    remember(ctx)
    flush()
  })

  pi.on("plan_review_resolved", async (event, ctx) => {
    if (!isMain(ctx) || !event?.reviewId) return
    mainCtx = ctx
    if (unblock(`review:${event.reviewId}`)) flush()
  })

  pi.on("tool_execution_start", async (event, ctx) => {
    if (!isMain(ctx)) return
    mainCtx = ctx
    if (event?.toolName !== "ask" || ctx?.hasUI === false || !event?.toolCallId) return
    block(ctx, `ask:${event.toolCallId}`)
    remember(ctx)
    flush()
  })

  pi.on("tool_execution_end", async (event, ctx) => {
    if (!isMain(ctx) || !event?.toolCallId) return
    mainCtx = ctx
    if (unblock(`ask:${event.toolCallId}`)) flush()
  })

  pi.on("session_info_changed", async (_event, ctx) => {
    if (!isMain(ctx)) return
    mainCtx = ctx
    remember(ctx)
    flush()
  })

  pi.on("session_shutdown", async (_event, ctx) => {
    if (!isMain(ctx)) return
    client.close()
  })
}
