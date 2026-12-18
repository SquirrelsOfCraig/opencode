export * as ListAgentsTool from "./list-agents.js"

import type { Context } from "@opencode/plugin/effect/plugin"
import { TokenUsage } from "@opencode/schema/token-usage"
import { Effect, Schema } from "effect"
import { Session } from "../../session.js"
import { SessionContextLimit } from "../../session/context-limit.js"
import { toolFailure } from "../runtime.js"

export const Input = Schema.Struct({})

export const AgentNode = Schema.Struct({
  sessionID: Session.ID,
  parentID: Schema.optionalKey(Session.ID),
  title: Schema.optionalKey(Schema.String),
  agent: Schema.optionalKey(Schema.String),
  status: Schema.Literals(["running", "compacting", "idle"]),
  contextTokens: Schema.optionalKey(Schema.Number),
  maxContextTokens: Schema.optionalKey(Schema.Number),
  isSelf: Schema.Boolean,
  isRoot: Schema.Boolean,
  depth: Schema.Number,
})

export const Output = Schema.Struct({
  rootSessionID: Session.ID,
  agents: Schema.Array(AgentNode),
  tree: Schema.String,
})

type NodeInfo = {
  readonly session: Session.Info
  readonly status: "running" | "compacting" | "idle"
  readonly contextTokens: number | undefined
  readonly maxContextTokens: number | undefined
  readonly isSelf: boolean
  readonly isRoot: boolean
  readonly depth: number
}

const formatTokens = (contextTokens: number | undefined, maxContextTokens: number | undefined) => {
  if (contextTokens !== undefined && maxContextTokens !== undefined)
    return `${contextTokens.toLocaleString("en-US")} / ${maxContextTokens.toLocaleString("en-US")} ctx`
  if (contextTokens !== undefined) return `${contextTokens.toLocaleString("en-US")} ctx`
  if (maxContextTokens !== undefined) return `max ${maxContextTokens.toLocaleString("en-US")} ctx`
  return undefined
}

const formatLine = (node: NodeInfo, prefix: string) => {
  const label = [
    node.session.id,
    node.session.title ? `"${node.session.title}"` : undefined,
    node.session.agent ? `[${node.session.agent}]` : undefined,
    node.isRoot ? "(root)" : undefined,
    node.isSelf ? "(you)" : undefined,
  ]
    .filter((part): part is string => part !== undefined)
    .join(" ")
  const stats = [node.status, formatTokens(node.contextTokens, node.maxContextTokens)]
    .filter((part): part is string => part !== undefined)
    .join(", ")
  return `${prefix}${label} — ${stats}`
}

export const Plugin = {
  id: "opencode.tool.list-agents",
  effect: Effect.fn("ListAgentsTool.Plugin")(function* (ctx: Context) {
    const sessions = yield* Session.Service

    const findRoot = Effect.fnUntraced(function* (start: Session.Info) {
      const seen = new Set<Session.ID>([start.id])
      let current = start
      while (current.parentID !== undefined && !seen.has(current.parentID)) {
        const parent = yield* sessions.get(current.parentID).pipe(Effect.orElseSucceed(() => undefined))
        if (parent === undefined) break
        seen.add(parent.id)
        current = parent
      }
      return current
    })

    const listChildren = Effect.fnUntraced(function* (parentID: Session.ID) {
      const children: Session.Info[] = []
      let cursor: Session.ListCursor | undefined
      while (true) {
        const page = yield* sessions.list(cursor ? { cursor, limit: 1000 } : { parentID, order: "asc", limit: 1000 })
        children.push(...page.data)
        if (page.cursor.next === undefined) return children
        cursor = page.cursor.next
      }
    })

    const inspectSession = Effect.fnUntraced(function* (
      session: Session.Info,
      active: ReadonlySet<Session.ID>,
      selfID: Session.ID,
      rootID: Session.ID,
      depth: number,
    ): Effect.fn.Return<NodeInfo> {
      const isTimeBusy =
        session.time.busy !== undefined &&
        (session.time.idle === undefined || session.time.idle < session.time.busy)
      const busy = active.has(session.id) || isTimeBusy
      const [latest] = busy
        ? yield* sessions.messages({ sessionID: session.id, limit: 1, order: "desc" }).pipe(Effect.orElseSucceed(() => []))
        : [undefined]
      const status = !busy
        ? ("idle" as const)
        : latest?.type === "compaction" && latest.status === "running"
          ? ("compacting" as const)
          : ("running" as const)

      const assistant =
        latest?.type === "assistant" && latest.tokens !== undefined
          ? latest
          : (yield* sessions
              .messages({ sessionID: session.id, limit: 1, order: "desc", type: "assistant" })
              .pipe(Effect.orElseSucceed(() => [])))[0]
      const measured =
        assistant?.type === "assistant" && assistant.tokens !== undefined
          ? TokenUsage.total(assistant.tokens)
          : undefined
      const fallback = TokenUsage.total(session.tokens)
      const contextTokens = measured ?? (fallback > 0 ? fallback : undefined)

      return {
        session,
        status,
        contextTokens,
        maxContextTokens: SessionContextLimit.sessionMaxContextTokens(session.metadata),
        isSelf: session.id === selfID,
        isRoot: session.id === rootID,
        depth,
      }
    })

    yield* ctx.tool
      .transform((editor) => {
        editor.add({
          name: "list_agents",
          description:
            "List all agent sessions in the current session tree (showing who started whom, live status, and context usage) so you can inspect active/idle agents and get session IDs for send_message or wait_agent.",
          input: Input,
          output: Output,
          options: { codemode: false },
          execute: (_input, context) =>
            Effect.gen(function* () {
              const self = yield* sessions.get(context.sessionID)
              const root = yield* findRoot(self)
              const active = yield* sessions.active

              const childrenByParent = new Map<Session.ID, Session.Info[]>()
              const seen = new Set<Session.ID>([root.id])
              const queue: Session.Info[] = [root]

              while (queue.length > 0) {
                const batch = queue.splice(0, queue.length)
                const childLists = yield* Effect.forEach(batch, (item) => listChildren(item.id), {
                  concurrency: "unbounded",
                })
                for (let i = 0; i < batch.length; i++) {
                  const parent = batch[i]!
                  const unique = childLists[i]!.filter((child) => {
                    if (seen.has(child.id)) return false
                    seen.add(child.id)
                    return true
                  })
                  childrenByParent.set(parent.id, unique)
                  queue.push(...unique)
                }
              }

              const ordered: Array<{
                readonly session: Session.Info
                readonly depth: number
                readonly prefix: string
              }> = []
              const walk = (session: Session.Info, depth: number, ancestorPrefix: string, isLast: boolean) => {
                const prefix = depth === 0 ? "" : `${ancestorPrefix}${isLast ? "└─ " : "├─ "}`
                ordered.push({ session, depth, prefix })
                const children = childrenByParent.get(session.id) ?? []
                const nextAncestor = depth === 0 ? "" : `${ancestorPrefix}${isLast ? "   " : "│  "}`
                children.forEach((child, index) => walk(child, depth + 1, nextAncestor, index === children.length - 1))
              }
              walk(root, 0, "", true)

              const inspected = yield* Effect.forEach(
                ordered,
                (entry) => inspectSession(entry.session, active, self.id, root.id, entry.depth),
                { concurrency: "unbounded" },
              )

              const tree = inspected.map((node, index) => formatLine(node, ordered[index]!.prefix)).join("\n")
              const agents = inspected.map((node) => ({
                sessionID: node.session.id,
                ...(node.session.parentID === undefined ? {} : { parentID: node.session.parentID }),
                ...(node.session.title === undefined ? {} : { title: node.session.title }),
                ...(node.session.agent === undefined ? {} : { agent: node.session.agent }),
                status: node.status,
                ...(node.contextTokens === undefined ? {} : { contextTokens: node.contextTokens }),
                ...(node.maxContextTokens === undefined ? {} : { maxContextTokens: node.maxContextTokens }),
                isSelf: node.isSelf,
                isRoot: node.isRoot,
                depth: node.depth,
              }))

              return {
                output: { rootSessionID: root.id, agents, tree },
                content: tree,
              }
            }).pipe(Effect.mapError(toolFailure("Unable to list agents"))),
        })
      })
      .pipe(Effect.orDie)
  }),
}
