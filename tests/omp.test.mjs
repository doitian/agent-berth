import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { test } from "node:test"

const source = readFileSync(
  new URL("../src/providers/hooks/omp.ts", import.meta.url),
  "utf8"
)
  .replace(/^import .*$/gm, "")
  .replace("export default", "return")

function boot({
  sessionId = "ses-main",
  cwd = "/work",
  idle = true,
  hasUI = true,
  entries = [],
  sessionName,
  env = {},
} = {}) {
  const messages = []
  const reports = []
  const sockets = []
  const timers = []
  const handlers = new Map()
  let intervals = 0
  let currentId = sessionId
  let currentCwd = cwd
  let currentIdle = idle
  let currentHasUI = hasUI
  let currentEntries = entries
  let currentName = sessionName

  const createConnection = (target) => {
    const listeners = new Map()
    const sock = {
      target,
      destroyed: false,
      unreffed: false,
      resumed: false,
      unref() {
        this.unreffed = true
      },
      resume() {
        this.resumed = true
      },
      on(event, fn) {
        if (!listeners.has(event)) listeners.set(event, [])
        listeners.get(event).push(fn)
      },
      emit(event, ...args) {
        for (const fn of listeners.get(event) ?? []) fn(...args)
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
    queueMicrotask(() => {
      if (!sock.destroyed) sock.emit("connect")
    })
    return sock
  }

  const factory = new Function(
    "createConnection",
    "tmpdir",
    "join",
    "setInterval",
    "clearInterval",
    "setTimeout",
    "clearTimeout",
    "process",
    `"use strict";\n${source}`
  )(
    createConnection,
    () => "/tmp",
    (...parts) => parts.join("/"),
    () => {
      intervals += 1
      return { unref() {} }
    },
    () => {},
    (callback, delay) => {
      const token = { callback, delay, cleared: false, unref() {} }
      timers.push(token)
      return token
    },
    (token) => {
      if (token) token.cleared = true
    },
    { pid: 7777, platform: "darwin", env, cwd: () => "/fallback" }
  )

  const api = {
    on(event, handler) {
      if (!handlers.has(event)) handlers.set(event, [])
      handlers.get(event).push(handler)
    },
    getSessionName() {
      return currentName
    },
  }
  factory(api)

  function makeCtx(overrides = {}) {
    const sid = overrides.sessionId ?? currentId
    const entriesList = overrides.entries ?? currentEntries
    const idleFlag = overrides.idle ?? currentIdle
    return {
      cwd: overrides.cwd ?? currentCwd,
      hasUI: overrides.hasUI ?? currentHasUI,
      agent: overrides.agent ?? { kind: "main", id: "Main", name: "main", depth: 0 },
      isIdle: () => idleFlag,
      sessionManager: {
        getSessionId: () => sid,
        getSessionFile: () => `/omp/sessions/2026_${sid}.jsonl`,
        getEntries: () => entriesList,
      },
    }
  }

  return {
    messages,
    reports,
    sockets,
    timers,
    get intervalCount() {
      return intervals
    },
    setSession({ sessionId: nextId, cwd: nextCwd, idle: nextIdle, entries: nextEntries } = {}) {
      if (nextId !== undefined) currentId = nextId
      if (nextCwd !== undefined) currentCwd = nextCwd
      if (nextIdle !== undefined) currentIdle = nextIdle
      if (nextEntries !== undefined) currentEntries = nextEntries
    },
    setSessionName(name) {
      currentName = name
    },
    setHasUI(flag) {
      currentHasUI = flag
    },
    async emit(name, event = {}, ctxOverrides = {}) {
      const ctx = makeCtx(ctxOverrides)
      for (const handler of handlers.get(name) ?? []) {
        await handler(event, ctx)
      }
      await Promise.resolve()
    },
    async disconnectAndReconnect() {
      sockets.at(-1).emit("close")
      const pending = timers.filter((t) => !t.cleared)
      assert.equal(pending.length, 1)
      pending[0].cleared = true
      pending[0].callback()
      await Promise.resolve()
    },
  }
}

test("sends persistent notify over local socket with zero timers", async () => {
  const app = boot({ env: { AGENT_BERTH_SOCK: "/run/test.sock", AGENT_BERTH_DELEGATOR: "boss12" } })
  await app.emit("session_start", { type: "session_start" })
  assert.equal(app.intervalCount, 0)
  assert.equal(app.sockets.length, 1)
  assert.equal(app.sockets[0].target, "/run/test.sock")
  assert.equal(app.sockets[0].unreffed, true)
  assert.equal(app.sockets[0].resumed, true)
  assert.deepEqual(app.messages.at(-1), {
    op: "notify",
    provider: "omp",
    persistent: true,
    payload: {
      id: "7777",
      pid: 7777,
      cwd: "/work",
      status: {},
      titles: {},
      blocking: [],
      delegator: "boss12",
    },
  })

  // Unchanged state does not re-transmit.
  const count = app.messages.length
  await app.emit("session_start", { type: "session_start" })
  assert.equal(app.messages.length, count)
})

test("reconnects and replays latest state after server restart", async () => {
  const app = boot()
  await app.emit("session_start", { type: "session_start" })
  await app.emit("agent_start", { type: "agent_start" })
  assert.equal(app.sockets.length, 1)
  assert.deepEqual(app.reports.at(-1).status, { "ses-main": "busy" })

  const beforeReconnect = app.reports.length
  await app.disconnectAndReconnect()
  assert.equal(app.sockets.length, 2)
  assert.equal(app.reports.length, beforeReconnect + 1)
  assert.deepEqual(app.reports.at(-1).status, { "ses-main": "busy" })
})

test("agent_end with willContinue stays busy until terminal agent_end", async () => {
  const app = boot()
  await app.emit("session_start", { type: "session_start" })
  await app.emit("before_agent_start", {
    type: "before_agent_start",
    reason: "prompt",
    prompt: "Fix   the\nparser",
  })
  await app.emit("agent_start", { type: "agent_start" })
  assert.deepEqual(app.reports.at(-1).status, { "ses-main": "busy" })
  assert.deepEqual(app.reports.at(-1).titles, { "ses-main": "Fix the parser" })

  const beforePause = app.reports.length
  await app.emit("agent_end", { type: "agent_end", messages: [], willContinue: true })
  assert.equal(app.reports.length, beforePause)

  await app.emit("agent_end", { type: "agent_end", messages: [] })
  assert.deepEqual(app.reports.at(-1).status, { "ses-main": "idle" })
})

test("ignores non-main subagent events across every handler", async () => {
  const sub = { kind: "sub", id: "0-task", name: "task", depth: 1, parentId: "Main" }

  const subOnly = boot()
  await subOnly.emit("session_start", { type: "session_start" }, { sessionId: "ses-sub", agent: sub })
  await subOnly.emit("agent_start", { type: "agent_start" }, { sessionId: "ses-sub", agent: sub })
  assert.equal(subOnly.sockets.length, 0)
  assert.equal(subOnly.reports.length, 0)

  const app = boot()
  await app.emit("session_start", { type: "session_start" })
  await app.emit("agent_start", { type: "agent_start" })
  const baseline = app.reports.length

  await app.emit(
    "before_agent_start",
    { type: "before_agent_start", reason: "prompt", prompt: "Subagent work" },
    { sessionId: "ses-sub", agent: sub }
  )
  await app.emit("agent_start", { type: "agent_start" }, { sessionId: "ses-sub", agent: sub })
  await app.emit(
    "tool_approval_requested",
    { type: "tool_approval_requested", approvalId: "a-sub", sessionId: "ses-sub" },
    { sessionId: "ses-sub", agent: sub }
  )
  await app.emit(
    "plan_review_requested",
    { type: "plan_review_requested", reviewId: "r-sub", sessionId: "ses-sub" },
    { sessionId: "ses-sub", agent: sub }
  )
  await app.emit(
    "tool_execution_start",
    { type: "tool_execution_start", toolCallId: "tc-sub", toolName: "ask" },
    { sessionId: "ses-sub", agent: sub }
  )
  await app.emit("agent_end", { type: "agent_end", messages: [] }, { sessionId: "ses-main", agent: sub })
  await app.emit("session_shutdown", { type: "session_shutdown" }, { sessionId: "ses-sub", agent: sub })

  assert.equal(app.reports.length, baseline)
  assert.equal(app.sockets[0].destroyed, false)
})

test("tracks tool approvals, plan reviews, and interactive ask blockers", async () => {
  const app = boot()
  await app.emit("session_start", { type: "session_start" })
  await app.emit("agent_start", { type: "agent_start" })

  await app.emit("tool_approval_requested", {
    type: "tool_approval_requested",
    approvalId: "app-1",
    sessionId: "ses-main",
  })
  await app.emit("plan_review_requested", {
    type: "plan_review_requested",
    reviewId: "rev-1",
    sessionId: "ses-main",
  })
  assert.deepEqual(app.reports.at(-1).blocking, ["ses-main"])

  await app.emit("tool_approval_resolved", {
    type: "tool_approval_resolved",
    approvalId: "app-1",
    sessionId: "ses-main",
  })
  assert.deepEqual(app.reports.at(-1).blocking, ["ses-main"])

  await app.emit("plan_review_resolved", {
    type: "plan_review_resolved",
    reviewId: "rev-1",
    sessionId: "ses-main",
  })
  assert.deepEqual(app.reports.at(-1).blocking, [])

  const beforeBash = app.reports.length
  await app.emit("tool_execution_start", {
    type: "tool_execution_start",
    toolCallId: "bash-1",
    toolName: "bash",
  })
  await app.emit("tool_execution_end", {
    type: "tool_execution_end",
    toolCallId: "bash-1",
    toolName: "bash",
  })
  assert.equal(app.reports.length, beforeBash)

  await app.emit("tool_execution_start", {
    type: "tool_execution_start",
    toolCallId: "ask-1",
    toolName: "ask",
  })
  assert.deepEqual(app.reports.at(-1).blocking, ["ses-main"])
  await app.emit("tool_execution_end", {
    type: "tool_execution_end",
    toolCallId: "ask-1",
    toolName: "ask",
  })
  assert.deepEqual(app.reports.at(-1).blocking, [])

  app.setHasUI(false)
  const beforeHeadlessAsk = app.reports.length
  await app.emit("tool_execution_start", {
    type: "tool_execution_start",
    toolCallId: "ask-headless",
    toolName: "ask",
  })
  assert.equal(app.reports.length, beforeHeadlessAsk)
})

test("terminal agent_end clears unanswered blockers while willContinue keeps them", async () => {
  const app = boot()
  await app.emit("agent_start", { type: "agent_start" })
  await app.emit("tool_approval_requested", {
    type: "tool_approval_requested",
    approvalId: "app-open",
    sessionId: "ses-main",
  })
  await app.emit("agent_end", { type: "agent_end", messages: [], willContinue: true })
  assert.deepEqual(app.reports.at(-1).blocking, ["ses-main"])

  await app.emit("agent_end", { type: "agent_end", messages: [] })
  assert.deepEqual(app.reports.at(-1).blocking, [])
  assert.deepEqual(app.reports.at(-1).status, { "ses-main": "idle" })
})

test("session_switch and fork session_branch clear blockers and prune previous sessions", async () => {
  for (const [eventName, reason] of [
    ["session_switch", "new"],
    ["session_switch", "resume"],
    ["session_switch", "fork"],
    ["session_branch", "fork"],
  ]) {
    const app = boot({ sessionId: "ses-1" })
    await app.emit("agent_start", { type: "agent_start" })
    await app.emit("agent_end", { type: "agent_end", messages: [] })
    await app.emit("plan_review_requested", {
      type: "plan_review_requested",
      reviewId: "idle-review",
      sessionId: "ses-1",
    })
    assert.deepEqual(app.reports.at(-1).blocking, ["ses-1"])

    app.setSession({ sessionId: "ses-2", idle: true })
    await app.emit(eventName, { type: eventName, reason })
    assert.deepEqual(app.reports.at(-1).status, {}, `${eventName}:${reason}`)
    assert.deepEqual(app.reports.at(-1).blocking, [], `${eventName}:${reason}`)
  }

  const rewound = boot({ sessionId: "ses-1" })
  await rewound.emit("agent_start", { type: "agent_start" })
  await rewound.emit("agent_end", { type: "agent_end", messages: [] })
  await rewound.emit("session_branch", { type: "session_branch", reason: "branch" })
  assert.deepEqual(rewound.reports.at(-1).status, { "ses-1": "idle" })
})

test("refreshes auto-generated and renamed session titles and closes socket on shutdown", async () => {
  const app = boot({
    entries: [{ message: { role: "user", content: [{ type: "text", text: "Initial message" }] } }],
  })
  await app.emit("agent_start", { type: "agent_start" })
  assert.equal(app.reports.at(-1).titles["ses-main"], "Initial message")

  app.setSessionName("Auto title")
  await app.emit("session_info_changed", { type: "session_info_changed" })
  assert.equal(app.reports.at(-1).titles["ses-main"], "Auto title")

  app.setSessionName("Renamed title")
  await app.emit("session_info_changed", { type: "session_info_changed" })
  assert.equal(app.reports.at(-1).titles["ses-main"], "Renamed title")

  app.setSessionName(undefined)
  await app.emit("session_info_changed", { type: "session_info_changed" })
  assert.equal(app.reports.at(-1).titles["ses-main"], "Initial message")

  await app.emit("session_shutdown", { type: "session_shutdown" })
  assert.equal(app.sockets[0].destroyed, true)
})
