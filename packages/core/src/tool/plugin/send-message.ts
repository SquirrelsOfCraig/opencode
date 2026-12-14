export * as SendMessageTool from "./send-message.js"

import { Message, ToolFailure } from "@opencode/ai/effect"
import type { Context } from "@opencode/plugin/effect/plugin"
import type { SessionHooks, SessionRequestMessage } from "@opencode/plugin/effect/session"
import { Effect, Option, Schema } from "effect"
import { Config } from "../../config.js"
import { Session } from "../../session.js"
import { SubagentDepth } from "../../session/subagent-depth.js"
import { toolFailure } from "../runtime.js"

const originKey = "agentMessageOrigin"
const Origin = Schema.Struct({ [originKey]: Schema.Struct({ sessionID: Session.ID }) })
const NonEmpty = Schema.String.check(Schema.isMinLength(1))

export const Input = Schema.Struct({
  recipient: Session.ID.annotate({
    description: "Session ID of the agent to message (parent, subagent, or peer).",
  }),
  message: NonEmpty.annotate({
    description: "Content of the message.",
  }),
})

export const Output = Schema.Struct({
  delivered: Schema.Boolean,
  recipient: Session.ID,
})

export const Plugin = {
  id: "opencode.tool.send-message",
  effect: Effect.fn("SendMessageTool.Plugin")(function* (ctx: Context) {
    const sessions = yield* Session.Service
    const config = yield* Config.Service

    const notice = (event: SessionHooks["context"]) =>
      Effect.sync(() => {
        event.messages = event.messages.flatMap<SessionRequestMessage>((message) => {
          if (message.role !== "user") return [message]
          const origin = Schema.decodeUnknownOption(Origin)(message.metadata)
          if (Option.isNone(origin)) return [message]
          return [
            Message.user(`[Message from agent session ${origin.value[originKey].sessionID}]`),
            message,
          ]
        })
      })

    yield* ctx.session.hook("context", notice)
    yield* ctx.session.hook("compaction", notice)
    yield* ctx.session.hook("generate", notice)

    yield* ctx.tool
      .transform((editor) => {
        editor.add({
          name: "send_message",
          description: "Send a message to another agent (parent, subagent, or peer). Not a channel to the user.",
          input: Input,
          output: Output,
          options: { namespace: "opencode", codemode: true },
          execute: (input, context) =>
            Effect.gen(function* () {
              const from = yield* sessions.get(context.sessionID)
              const limit = yield* SubagentDepth.reached(from, sessions, config)
              if (limit !== undefined)
                return yield* new ToolFailure({
                  message: `Subagent depth limit reached (${limit}), so this session can't message other sessions.`,
                })
              const target = yield* sessions.get(input.recipient)
              if (target.id === from.id)
                return yield* new ToolFailure({ message: "Cannot send a message to yourself." })
              yield* sessions.prompt({
                sessionID: target.id,
                text: input.message,
                delivery: "steer",
                metadata: { [originKey]: { sessionID: from.id } },
              })
              return {
                output: { delivered: true, recipient: target.id },
                content: `Message sent to ${target.id}.`,
              }
            }).pipe(Effect.mapError(toolFailure(`Unable to send message to ${input.recipient}`))),
        })
      })
      .pipe(Effect.orDie)
  }),
}
