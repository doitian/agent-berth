import { spawn } from "node:child_process"

const BERTH_BIN = __AGENT_BERTH_BIN__

export default function (pi) {
  const seen = new Set()
  const running = new Set()
  const blockers = new Map()
  const names = new Map()
  const named = new Set()
  const prompts = new Map()
  let mainCtx
  let heartbeat
  let inflight = false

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
    if (inflight) return
    inflight = true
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
    const body = JSON.stringify({
      id: String(process.pid),
      cwd: mainCtx?.cwd || process.cwd(),
      status,
      titles,
      blocking,
    })
    try {
      const child = spawn(BERTH_BIN, ["notify", "--provider", "omp"], {
        stdio: ["pipe", "ignore", "ignore"],
        windowsHide: true,
      })
      child.on("error", () => {})
      child.stdin.on("error", () => {})
      child.stdin.end(body)
    } catch {}
    inflight = false
  }

  function start() {
    if (heartbeat) return
    heartbeat = setInterval(flush, 1000)
    heartbeat.unref?.()
  }

  function stop() {
    if (heartbeat) clearInterval(heartbeat)
    heartbeat = undefined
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
    start()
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
    start()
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
    start()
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
    start()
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
    start()
    flush()
  })

  pi.on("tool_execution_end", async (event, ctx) => {
    if (!isMain(ctx) || !event?.toolCallId) return
    mainCtx = ctx
    if (unblock(`ask:${event.toolCallId}`)) flush()
  })

  pi.on("session_shutdown", async (_event, ctx) => {
    if (!isMain(ctx)) return
    stop()
  })
}
