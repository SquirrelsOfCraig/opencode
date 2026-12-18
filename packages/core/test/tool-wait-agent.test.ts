import { describe, expect } from "bun:test"
import { Effect, Fiber } from "effect"
import { TestClock } from "effect/testing"
import { Bus } from "@opencode/core/bus"
import { Location } from "@opencode/core/location"
import { Plugin } from "@opencode/core/plugin"
import { PluginHooks } from "@opencode/core/plugin/hooks"
import { ToolInputRepairPlugin } from "@opencode/core/plugin/tool-input-repair"
import { Session } from "@opencode/core/session"
import { SessionEvent } from "@opencode/core/session/event"
import { Tool } from "@opencode/core/tool"
import { WaitAgentTool } from "@opencode/core/tool/plugin/wait-agent"
import { testEffect } from "./lib/effect"
import { executeTool, registerToolPlugin, toolIdentity } from "./lib/tool"
import { PluginTestLayer } from "./plugin/fixture"

const it = testEffect(PluginTestLayer)

const activateWaitAgent = Effect.gen(function* () {
  const hooks = yield* PluginHooks.Service
  yield* registerToolPlugin(WaitAgentTool.Plugin, {}, (name, callback) => hooks.register("tool", name, callback))
})

describe("WaitAgentTool", () => {
  it.effect("exposes a clean number schema for timeoutMs without anyOf", () =>
    Effect.gen(function* () {
      const registry = yield* Tool.Service
      yield* activateWaitAgent

      const snapshot = yield* registry.snapshot()
      const definition = snapshot.definitions.find((tool) => tool.name === WaitAgentTool.name)
      expect(definition?.inputSchema.properties).toMatchObject({
        timeoutMs: {
          type: "number",
          description: "Maximum time to wait in milliseconds (default and max: 270000).",
        },
      })
    }),
  )

  it.effect("accepts numeric and stringified timeoutMs and rejects non-numeric strings", () =>
    Effect.gen(function* () {
      const registry = yield* Tool.Service
      const sessions = yield* Session.Service
      const bus = yield* Bus.Service
      const location = yield* Location.Service
      yield* activateWaitAgent

      const caller = yield* sessions.create({ location: Location.Ref.make({ directory: location.directory }) })
      const idleTarget = yield* sessions.create({ parentID: caller.id })
      const busyTarget = yield* sessions.create({ parentID: caller.id })
      yield* bus.publish(SessionEvent.Execution.Started, { sessionID: busyTarget.id })

      for (const [id, timeoutMs] of [
        ["call-num", 180_000],
        ["call-str", "180000"],
      ] as const) {
        const result = yield* executeTool(registry, {
          sessionID: caller.id,
          ...toolIdentity,
          call: {
            type: "tool-call",
            id,
            name: WaitAgentTool.name,
            input: { sessionID: idleTarget.id, timeoutMs },
          },
        })
        expect(result).toMatchObject({
          status: "completed",
          output: { sessionID: idleTarget.id, status: "idle" },
        })
      }

      const waiting = yield* executeTool(registry, {
        sessionID: caller.id,
        ...toolIdentity,
        call: {
          type: "tool-call",
          id: "call-busy-str",
          name: WaitAgentTool.name,
          input: { sessionID: busyTarget.id, timeoutMs: "180000" },
        },
      }).pipe(Effect.forkChild({ startImmediately: true }))

      yield* TestClock.adjust("179 seconds")
      expect(waiting.pollUnsafe()).toBeUndefined()
      yield* TestClock.adjust("1 second")

      expect(yield* Fiber.join(waiting)).toMatchObject({
        status: "completed",
        output: { sessionID: busyTarget.id, status: "timeout" },
        content: [{ type: "text", text: expect.stringContaining("Timed out after 180000ms") }],
      })

      for (const [id, timeoutMs] of [
        ["call-abc", "abc"],
        ["call-empty", ""],
        ["call-inf", "Infinity"],
        ["call-nan", "NaN"],
      ] as const) {
        const failed = yield* executeTool(registry, {
          sessionID: caller.id,
          ...toolIdentity,
          call: {
            type: "tool-call",
            id,
            name: WaitAgentTool.name,
            input: { sessionID: idleTarget.id, timeoutMs },
          },
        })
        expect(failed.status).toBe("error")
        expect(failed.error?.type).toBe("tool.execution")
        expect(failed.error?.message).toContain('Invalid arguments for tool "wait_agent"')
        expect(failed.error?.message).toContain("timeoutMs: Expected number")
      }
    }),
  )

  it.effect("repairs stringified timeoutMs through ToolInputRepairPlugin alone and alongside WaitAgentTool", () =>
    Effect.gen(function* () {
      const plugins = yield* Plugin.Service
      const registry = yield* Tool.Service
      const sessions = yield* Session.Service
      const location = yield* Location.Service
      const seen: unknown[] = []
      yield* plugins.activate([{ ...ToolInputRepairPlugin.Plugin, revision: "1" }])
      // Also verify ToolInputRepairPlugin repairs WaitAgentTool.Input without WaitAgentTool's own hook.
      yield* registry.transform((editor) =>
        editor.add({
          name: "wait_agent_schema_only",
          options: { codemode: false },
          description: "Schema check",
          input: WaitAgentTool.Input,
          output: WaitAgentTool.Output,
          execute: (input) =>
            Effect.sync(() => {
              seen.push(input)
              return { output: { sessionID: input.sessionID, status: "idle" as const }, content: "idle" }
            }),
        }),
      )
      yield* activateWaitAgent

      const caller = yield* sessions.create({ location: Location.Ref.make({ directory: location.directory }) })
      const target = yield* sessions.create({ parentID: caller.id })

      yield* executeTool(registry, {
        sessionID: caller.id,
        ...toolIdentity,
        call: {
          type: "tool-call",
          id: "call-schema-only-repair",
          name: "wait_agent_schema_only",
          input: { sessionID: target.id, timeoutMs: "180000" },
        },
      })
      expect(seen).toEqual([{ sessionID: target.id, timeoutMs: 180_000 }])

      for (const [id, input] of [
        ["call-repair-str", { sessionID: target.id, timeoutMs: "180000" }],
        ["call-repair-json", JSON.stringify({ sessionID: target.id, timeoutMs: "180000" })],
      ] as const) {
        const result = yield* executeTool(registry, {
          sessionID: caller.id,
          ...toolIdentity,
          call: { type: "tool-call", id, name: WaitAgentTool.name, input },
        })
        expect(result).toMatchObject({
          status: "completed",
          output: { sessionID: target.id, status: "idle" },
        })
      }

      const failed = yield* executeTool(registry, {
        sessionID: caller.id,
        ...toolIdentity,
        call: {
          type: "tool-call",
          id: "call-repair-invalid",
          name: WaitAgentTool.name,
          input: { sessionID: target.id, timeoutMs: "abc" },
        },
      })
      expect(failed.status).toBe("error")
      expect(failed.error?.type).toBe("tool.execution")
      expect(failed.error?.message).toContain('Invalid arguments for tool "wait_agent"')
      expect(failed.error?.message).toContain("timeoutMs: Expected number")
    }),
  )
})
