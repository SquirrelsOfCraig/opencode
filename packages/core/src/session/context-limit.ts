export * as SessionContextLimit from "./context-limit.js"

import type { Model } from "@opencode/schema/model"
import type { SessionSchema } from "./schema.js"

/** Minimum allowed per-session context token budget when `metadata.maxContextTokens` is configured. */
export const MIN_CONTEXT_TOKENS = 4_096

/** Reads a session's optional `metadata.maxContextTokens` cap, clamped to at least `MIN_CONTEXT_TOKENS`. */
export const sessionMaxContextTokens = (metadata: SessionSchema.Metadata | undefined): number | undefined => {
  const value = metadata?.maxContextTokens
  if (typeof value !== "number" || !Number.isFinite(value) || value <= 0) return undefined
  return Math.max(MIN_CONTEXT_TOKENS, Math.floor(value))
}

/** Clamps a model's context/input window to the session's `metadata.maxContextTokens` budget when present. */
export const effectiveLimit = (
  limit: Model.Info["limit"],
  metadata: SessionSchema.Metadata | undefined,
): Model.Info["limit"] => {
  const max = sessionMaxContextTokens(metadata)
  if (max === undefined) return limit
  const context = limit.context > 0 ? Math.min(limit.context, max) : max
  const input = limit.input && limit.input > 0 ? Math.min(limit.input, max) : limit.input
  return {
    ...limit,
    context,
    ...(input === undefined ? {} : { input }),
  }
}
