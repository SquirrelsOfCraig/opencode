export * as WaitAgentTool from "./wait-agent.js"

import { ToolFailure } from "@opencode/ai/effect"
import type { Context } from "@opencode/plugin/effect/plugin"
import { SessionEvent } from "@opencode/schema/session-event"
import { isRecord } from "@opencode/util/record"
import { Deferred, Duration, Effect, Schema, Stream } from "effect"
import { Bus } from "../../bus.js"
import { Session } from "../../session.js"
import { SubagentCompletion } from "../../session/subagent-completion.js"
import { coerceNumber, toolFailure } from "../runtime.js"

export const name = "wait_agent"

const DEFAULT_TIMEOUT_MS = 270_000
const MAX_TIMEOUT_MS = 270_000

/** Active wait edges: `waiterSessionID -> targetSessionID`. */
const waitingOn = new Map<Session.ID, Session.ID>()

function detectCycle(waiter: Session.ID, target: Session.ID): Session.ID[] | undefined {
  const path: Session.ID[] = [waiter, target]
  const seen = new Set<Session.ID>([waiter])
  let cur: Session.ID | undefined = target
  while (cur !== undefined) {
    const next = waitingOn.get(cur)
    if (next === undefined) return undefined
    path.push(next)
    if (next === waiter) return path
    if (seen.has(next)) return undefined
    seen.add(next)
    cur = next
  }
  return undefined
}

export const Input = Schema.Struct({
  sessionID: Session.ID.annotate({
    description: "Session ID of the agent to wait for (subagent, peer, or parent).",
  }),
  timeoutMs: Schema.optionalKey(Schema.Finite).annotate({
    description: "Maximum time to wait in milliseconds (default and max: 270000).",
  }),
})

export const Output = Schema.Struct({
  sessionID: Session.ID,
  status: Schema.Literals(["idle", "timeout"]),
  output: Schema.optionalKey(Schema.String),
})

export const Plugin = {
  id: "opencode.tool.wait-agent",
  effect: Effect.fn("WaitAgentTool.Plugin")(function* (ctx: Context) {
    const sessions = yield* Session.Service
    const bus = yield* Bus.Service

    const lastResponse = Effect.fnUntraced(function* (sessionID: Session.ID) {
      const [lastAssistant] = yield* sessions.messages({
        sessionID,
        limit: 1,
        order: "desc",
        type: "assistant",
      })
      return lastAssistant ? SubagentCompletion.text(lastAssistant) : undefined
    })

    yield* ctx.tool
      .transform((editor) => {
        editor.add({
          name,
          description:
            "Wait for another agent session to finish its current run and become idle, returning its latest response. Detects wait cycles/deadlocks immediately and fails with an error so you can resolve the dependency or coordinate via send_message.",
          input: Input,
          output: Output,
          options: { codemode: false },
          execute: (input, context) =>
            Effect.scoped(
              Effect.gen(function* () {
                const callerID = context.sessionID
                const targetID = input.sessionID
                if (targetID === callerID)
                  return yield* new ToolFailure({ message: "Cannot wait on yourself." })

                yield* sessions.get(targetID)

                const cycle = detectCycle(callerID, targetID)
                if (cycle !== undefined) {
                  return yield* new ToolFailure({
                    message: `Deadlock detected: waiting on ${targetID} would form a cycle (${cycle.join(" -> ")}). Resolve the dependency yourself or use send_message to coordinate with ${targetID}.`,
                  })
                }

                const timeoutMs = Math.min(MAX_TIMEOUT_MS, Math.max(1, Math.round(input.timeoutMs ?? DEFAULT_TIMEOUT_MS)))

                return yield* Effect.acquireUseRelease(
                  Effect.sync(() => {
                    waitingOn.set(callerID, targetID)
                  }),
                  () =>
                    Effect.gen(function* () {
                      const done = yield* Deferred.make<void>()
                      yield* bus
                        .subscribe([
                          SessionEvent.Execution.Succeeded,
                          SessionEvent.Execution.Failed,
                          SessionEvent.Execution.Interrupted,
                        ])
                        .pipe(
                          Stream.runForEach((event) =>
                            event.data.sessionID === targetID ? Deferred.succeed(done, undefined) : Effect.void,
                          ),
                          Effect.forkScoped({ startImmediately: true }),
                        )

                      const current = yield* sessions.get(targetID)
                      const isIdle =
                        current.time.busy === undefined ||
                        (current.time.idle !== undefined && current.time.idle >= current.time.busy)
                      if (isIdle) {
                        const text = yield* lastResponse(targetID)
                        return {
                          output: {
                            sessionID: targetID,
                            status: "idle" as const,
                            ...(text === undefined ? {} : { output: text }),
                          },
                          content: text ?? `Agent ${targetID} is idle.`,
                        }
                      }

                      const completed = yield* Deferred.await(done).pipe(
                        Effect.as(true),
                        Effect.timeoutOption(Duration.millis(timeoutMs)),
                        Effect.map((opt) => opt._tag === "Some"),
                      )

                      if (!completed) {
                        return {
                          output: { sessionID: targetID, status: "timeout" as const },
                          content: `Timed out after ${timeoutMs}ms waiting for ${targetID}. Call wait_agent again or use send_message to check in.`,
                        }
                      }

                      // Direct children auto-deliver their full response via <background-result>;
                      // avoid duplicating a potentially large payload in the parent's context.
                      if (current.parentID === callerID) {
                        return {
                          output: { sessionID: targetID, status: "idle" as const },
                          content: `Subagent ${targetID} completed. Its full response is delivered in the background result.`,
                        }
                      }

                      const text = yield* lastResponse(targetID)
                      return {
                        output: {
                          sessionID: targetID,
                          status: "idle" as const,
                          ...(text === undefined ? {} : { output: text }),
                        },
                        content: text ?? `Agent ${targetID} completed.`,
                      }
                    }),
                  () =>
                    Effect.sync(() => {
                      if (waitingOn.get(callerID) === targetID) waitingOn.delete(callerID)
                    }),
                )
              }),
            ).pipe(Effect.mapError(toolFailure(`Unable to wait for agent ${input.sessionID}`))),
        })
      })
      .pipe(Effect.orDie)

    yield* ctx.tool.hook("execute.before", (event) =>
      Effect.sync(() => {
        if (event.tool !== name || !isRecord(event.input)) return
        const timeoutMs = coerceNumber(event.input.timeoutMs)
        if (timeoutMs === event.input.timeoutMs) return
        event.input = { ...event.input, timeoutMs }
      }),
    )
  }),
}
