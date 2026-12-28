import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import { setImmediate } from "node:timers/promises"
import { test } from "node:test"

const source = readFileSync(
  new URL("../src/providers/hooks/opencode-v2/index.js", import.meta.url),
  "utf8"
)
  .replace(/^import .*$/gm, "")
  .replace("export default", "return")

const tuiSource = readFileSync(
  new URL("../src/providers/hooks/opencode-v2/tui.js", import.meta.url),
  "utf8"
)
  .replace(/^import .*$/gm, "")
  .replace("export default", "return")

function makeSocketStub(messages, reports, sockets) {
  return (target) => {
    const listeners = new Map()
    const sock = {
      target,
      destroyed: false,
      unref() {},
      resume() {},
      on(event, fn) {
        if (!listeners.has(event)) listeners.set(event, [])
        listeners.get(event).push(fn)
        if (event === "connect" && !this.destroyed) fn()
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
    return sock
  }
}

async function reportsFor(events) {
  let intervals = 0
  const messages = []
  const reports = []
  const sockets = []
  const plugin = new Function(
    "createConnection",
    "tmpdir",
    "join",
    "setInterval",
    "clearInterval",
    "setTimeout",
    "clearTimeout",
    `"use strict";\n${source}`
  )(
    makeSocketStub(messages, reports, sockets),
    () => "/tmp",
    (...parts) => parts.join("/"),
    () => {
      intervals += 1
      return { unref() {} }
    },
    () => {},
    () => ({ unref() {} }),
    () => {}
  )
  const cleanup = await plugin.setup({
    location: { directory: "/work" },
    event: { subscribe: async function* () { yield* events } },
  })
  try {
    await setImmediate()
    assert.equal(intervals, 0)
    assert.ok(reports.length >= 1)
    assert.ok(messages.every((m) => m.op === "notify" && m.provider === "opencode" && m.persistent))
    return reports
  } finally {
    cleanup()
    if (sockets[0]) assert.equal(sockets[0].destroyed, true)
  }
}

const sessionID = "ses_interrupted"
const started = { type: "session.execution.started", data: { sessionID } }

test("a child restarted after interruption retires when it finishes", async () => {
  const events = [
    { type: "session.created", data: { info: { id: sessionID, parentID: "parent" } } },
    started,
    { type: "session.execution.interrupted", data: { sessionID, reason: "superseded" } },
    started,
    { type: "session.execution.succeeded", data: { sessionID } },
  ]
  const reports = await reportsFor(events)
  assert.deepEqual(reports.at(-1).status, {})
})

test("deleting a session forgets its child classification", async () => {
  const events = [
    { type: "session.created", data: { info: { id: sessionID, parentID: "parent" } } },
    { type: "session.deleted", data: { sessionID } },
    { type: "session.created", data: { info: { id: sessionID } } },
    started,
    { type: "session.execution.succeeded", data: { sessionID } },
  ]
  const reports = await reportsFor(events)
  assert.deepEqual(reports.at(-1).status, { [sessionID]: "idle" })
})

test("an unfinished execution stays busy and deduplicates repeated streaming deltas", async () => {
  const events = [
    started,
    { type: "session.text.delta", data: { sessionID } },
    { type: "session.text.delta", data: { sessionID } },
    { type: "session.tool.delta", data: { sessionID } },
  ]
  const reports = await reportsFor(events)
  assert.equal(reports.length, 1)
  assert.equal(reports[0].status[sessionID], "busy")
})

for (const terminal of [
  { type: "session.execution.succeeded", data: { sessionID } },
  { type: "session.execution.failed", data: { sessionID } },
  ...["user", "shutdown", "superseded", "inactivity"].map((reason) => ({
    type: "session.execution.interrupted", data: { sessionID, reason },
  })),
]) {
  const label = terminal.data.reason || terminal.type
  for (const child of [false, true]) {
    test(`${label} transitions ${child ? "child" : "root"} session out of busy`, async () => {
      const events = [
        { type: "session.execution.started", data: { sessionID: "ses_other" } },
        {
          type: "session.created",
          data: { info: { id: sessionID, ...(child ? { parentID: "parent" } : {}) } },
        },
        started,
        terminal,
      ]
      const reports = await reportsFor(events)
      assert.deepEqual(reports.at(-1).status, {
        ses_other: "busy",
        ...(child ? {} : { [sessionID]: "idle" }),
      })
    })
  }
}

test("tui plugin never transmits unchanged {front, tabs} state", () => {
  const messages = []
  const reports = []
  const sockets = []
  let tick
  let active = "ses-1"
  let tabs = [{ sessionID: "ses-1", active: true }, { sessionID: "ses-2", active: false }]

  const tui = new Function(
    "createConnection",
    "tmpdir",
    "join",
    "setInterval",
    "clearInterval",
    "setTimeout",
    "clearTimeout",
    `"use strict";\n${tuiSource}`
  )(
    makeSocketStub(messages, reports, sockets),
    () => "/tmp",
    (...parts) => parts.join("/"),
    (fn) => {
      tick = fn
      return { unref() {} }
    },
    () => {},
    () => ({ unref() {} }),
    () => {}
  )

  const cleanup = tui.setup({
    location: { directory: "/work" },
    ui: {
      router: { current: () => ({ type: "session", sessionID: active }) },
      tabs: { enabled: () => true, list: () => tabs },
    },
  })

  try {
    assert.equal(reports.length, 1)
    assert.equal(reports[0].front, "ses-1")
    assert.deepEqual(reports[0].tabs, ["ses-1", "ses-2"])

    // Repeated ticks with identical {front, tabs} send zero messages.
    tick()
    tick()
    tick()
    assert.equal(reports.length, 1)

    // Changing the front tab transmits once.
    active = "ses-2"
    tabs = [{ sessionID: "ses-1", active: false }, { sessionID: "ses-2", active: true }]
    tick()
    assert.equal(reports.length, 2)
    assert.equal(reports[1].front, "ses-2")
    tick()
    assert.equal(reports.length, 2)

    // Closing a tab transmits once.
    tabs = [{ sessionID: "ses-2", active: true }]
    tick()
    assert.equal(reports.length, 3)
    assert.deepEqual(reports[2].tabs, ["ses-2"])
  } finally {
    cleanup()
    assert.equal(sockets[0].destroyed, true)
  }
})
