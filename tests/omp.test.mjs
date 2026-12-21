import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { test } from "node:test"

const source = readFileSync(
  new URL("../src/providers/hooks/omp.ts", import.meta.url),
  "utf8"
)
  .replace('import { spawn } from "node:child_process"', "")
  .replace("__AGENT_BERTH_BIN__", '"agent-berth"')
  .replace("export default", "return")

function boot({
  sessionId = "ses-main",
  cwd = "/work",
  idle = true,
  hasUI = true,
  entries = [],
  sessionName,
} = {}) {
  const reports = []
  const spawns = []
  const handlers = new Map()
  let currentId = sessionId
  let currentCwd = cwd
  let currentIdle = idle
  let currentHasUI = hasUI
  let currentEntries = entries
  let currentName = sessionName
  let heartbeat
  let cleared = 0

  const spawn = (bin, args) => {
    spawns.push({ bin, args })
    return {
      on() {},
      stdin: {
        on() {},
        end(body) {
          reports.push(JSON.parse(body))
        },
      },
    }
  }

  const factory = new Function(
    "spawn",
    "setInterval",
    "clearInterval",
    "process",
    `"use strict";\n${source}`
  )(
    spawn,
    (callback) => {
      heartbeat = callback
      return { unref() {} }
    },
    () => {
      cleared += 1
      heartbeat = undefined
    },
    { pid: 7777, cwd: () => "/fallback" }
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
    reports,
    spawns,
    get hasHeartbeat() {
      return Boolean(heartbeat)
    },
    get clearedCount() {
      return cleared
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
    },
    beat() {
      heartbeat?.()
    },
  }
}

test("spawns agent-berth notify for the omp provider", async () => {
  const app = boot()
  await app.emit("session_start", { type: "session_start" })
  assert.equal(app.spawns.length, 1)
  assert.deepEqual(app.spawns[0], {
    bin: "agent-berth",
    args: ["notify", "--provider", "omp"],
  })
  assert.deepEqual(app.reports.at(-1), {
    id: "7777",
    cwd: "/work",
    status: {},
    titles: {},
    blocking: [],
  })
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
  app.beat()
  assert.deepEqual(app.reports.at(-1).status, { "ses-main": "busy" })

  await app.emit("agent_end", { type: "agent_end", messages: [] })
  assert.deepEqual(app.reports.at(-1).status, { "ses-main": "idle" })
})

test("ignores non-main subagent events across every handler", async () => {
  const sub = { kind: "sub", id: "0-task", name: "task", depth: 1, parentId: "Main" }

  const subOnly = boot()
  await subOnly.emit("session_start", { type: "session_start" }, { sessionId: "ses-sub", agent: sub })
  await subOnly.emit("agent_start", { type: "agent_start" }, { sessionId: "ses-sub", agent: sub })
  assert.equal(subOnly.hasHeartbeat, false)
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
  assert.equal(app.hasHeartbeat, true)
  app.beat()
  assert.deepEqual(app.reports.at(-1).status, { "ses-main": "busy" })
  assert.deepEqual(app.reports.at(-1).blocking, [])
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
  app.beat()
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

test("refreshes auto-generated and renamed session titles on flush", async () => {
  const app = boot({
    entries: [{ message: { role: "user", content: [{ type: "text", text: "Initial message" }] } }],
  })
  await app.emit("agent_start", { type: "agent_start" })
  assert.equal(app.reports.at(-1).titles["ses-main"], "Initial message")

  app.setSessionName("Auto title")
  app.beat()
  assert.equal(app.reports.at(-1).titles["ses-main"], "Auto title")

  app.setSessionName("Renamed title")
  app.beat()
  assert.equal(app.reports.at(-1).titles["ses-main"], "Renamed title")

  app.setSessionName(undefined)
  app.beat()
  assert.equal(app.reports.at(-1).titles["ses-main"], "Initial message")

  await app.emit("session_shutdown", { type: "session_shutdown" })
  assert.equal(app.clearedCount, 1)
  assert.equal(app.hasHeartbeat, false)
})
