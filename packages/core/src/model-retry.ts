export * as ModelRetry from "./model-retry.js"

import { AIError } from "@opencode/ai/effect"
import type { Provider } from "@opencode/schema/provider"
import { Clock, Duration, Effect, Pull, Schedule } from "effect"

interface Input {
  readonly cause: AIError
  readonly retry: boolean
}

/** Bound provider-requested delays so a hostile or buggy retry-after cannot stall a call for hours. */
const RETRY_AFTER_MAX = Duration.toMillis("15 minutes")

const retryAfter = (input: Input) => {
  if (input.cause.reason._tag === "RateLimit" || input.cause.reason._tag === "Provider")
    return input.cause.reason.retryAfterMs === undefined
      ? undefined
      : Math.min(input.cause.reason.retryAfterMs, RETRY_AFTER_MAX)
  return undefined
}

const DEFAULT_MAX_ATTEMPTS = 10
const DEFAULT_INITIAL_DELAY_MS = 2_000
const DEFAULT_MAX_DELAY_MS = 10_000
const DEFAULT_FACTOR = 2

// Exponential from 2s capped at 10s per gap, for 10 retries: 2, 4, 8, then 10 × 7, about 84s of
// waiting when every attempt fails (67–101s with jitter). `min` takes the faster schedule, so the
// cap applies per gap; `max` with `recurs` bounds the count.
const makeSchedule = (config?: Provider.Retry) => {
  const initial = Duration.millis(config?.initialDelayMs ?? DEFAULT_INITIAL_DELAY_MS)
  const cap = Duration.millis(config?.maxDelayMs ?? DEFAULT_MAX_DELAY_MS)
  const factor = config?.factor ?? DEFAULT_FACTOR
  const backoff = Schedule.min([Schedule.exponential(initial, factor), Schedule.spaced(cap)])
  const bounded =
    config?.maxAttempts === 0
      ? backoff
      : Schedule.max([backoff, Schedule.recurs(config?.maxAttempts ?? DEFAULT_MAX_ATTEMPTS)])
  return bounded.pipe(
    Schedule.jittered,
    Schedule.setInputType<Input>(),
    Schedule.modifyDelay(({ input, duration: delay }) => {
      const minimum = retryAfter(input)
      const duration = minimum === undefined ? delay : Duration.max(delay, Duration.millis(minimum))
      const ms = Math.ceil(Duration.toMillis(duration))
      const capped = config?.maxDelayMs === undefined ? ms : Math.min(ms, config.maxDelayMs)
      return Effect.succeed(Duration.millis(capped))
    }),
  )
}

// This machine has no network path to the provider: the host name didn't resolve, or there is no route or interface.
// While that lasts every attempt fails before reaching the provider, and the outage behind it (a router restart, a
// dropped VPN, a laptop between networks) usually outlasts the general allowance, so these retry on their own budget:
// exponential from 2s capped at 30s per gap, for up to an hour after the first one. A refused connection is left out:
// something answered, so it is the server's state.
const UNREACHABLE_CODES = new Set(["ENOTFOUND", "EAI_AGAIN", "ENETUNREACH", "EHOSTUNREACH", "ENETDOWN"])
export const UNREACHABLE_WINDOW = Duration.hours(1)
const UNREACHABLE_GAP_MAX = 30_000

/** Whether the failure says this machine has no network path to the provider's host. */
export const isUnreachable = (error: AIError) =>
  error.reason._tag === "Network" && error.reason.code !== undefined && UNREACHABLE_CODES.has(error.reason.code)

// A certificate failure is permanent until the trust store changes, so another attempt cannot fix it.
const CERTIFICATE_FAILURE =
  /(?:ERR_CERT_|ERR_TLS_CERT_|DEPTH_ZERO_SELF_SIGNED_CERT|SELF_SIGNED_CERT_IN_CHAIN|UNABLE_TO_VERIFY_LEAF_SIGNATURE|UNABLE_TO_GET_ISSUER_CERT|CERT_HAS_EXPIRED|CERT_NOT_YET_VALID|CERT_SIGNATURE_FAILURE|CERT_REVOKED|HOSTNAME_MISMATCH|UNKNOWN_CA|certificate verify failed|self[ -]signed certificate)/i

/** Whether the failure is certificate validation that another attempt cannot fix. */
export const isCertificateFailure = (reason: AIError["reason"]) =>
  reason._tag === "Network" && CERTIFICATE_FAILURE.test(`${reason.code ?? ""} ${reason.message}`)

const makeUnreachableSchedule = (config?: Provider.Retry) => {
  const initial = Duration.millis(config?.initialDelayMs ?? DEFAULT_INITIAL_DELAY_MS)
  const factor = config?.factor ?? DEFAULT_FACTOR
  const capMs =
    config?.maxDelayMs === undefined ? UNREACHABLE_GAP_MAX : Math.min(UNREACHABLE_GAP_MAX, config.maxDelayMs)
  const backoff = Schedule.min([Schedule.exponential(initial, factor), Schedule.spaced(Duration.millis(capMs))])
  const bounded =
    config?.maxAttempts === 0
      ? backoff
      : config?.maxAttempts === undefined
        ? Schedule.max([backoff, Schedule.during(UNREACHABLE_WINDOW)])
        : Schedule.max([backoff, Schedule.recurs(config.maxAttempts)])
  return bounded.pipe(
    Schedule.jittered,
    Schedule.setInputType<Input>(),
    // Jitter scales the capped gap by up to 1.2, so cap it again after.
    Schedule.modifyDelay(({ duration }) =>
      Effect.succeed(Duration.millis(Math.min(Math.ceil(Duration.toMillis(duration)), capMs))),
    ),
  )
}

// A timed-out attempt already waited minutes before failing, so the general allowance would let a
// dead provider hold a call for most of an hour. Cap those attempts well below it.
const MAX_TIMEOUT_RETRIES = 3

export const makePolicy = (config?: Provider.Retry) =>
  Effect.gen(function* () {
    const step = yield* Schedule.toStep(makeSchedule(config))
    const unreachable = yield* Schedule.toStep(makeUnreachableSchedule(config))
    let attempt = 1
    let timeouts = 0
    return (input: Input) =>
      Effect.gen(function* () {
        if (isCertificateFailure(input.cause.reason)) return undefined
        const now = yield* Clock.currentTimeMillis
        // Unreachable failures don't spend the general allowance, so a flaky link that also drops streams keeps it.
        const next = yield* (input.retry && isUnreachable(input.cause) ? unreachable : step)(now, input).pipe(
          Pull.catchDone(() => Effect.succeed(undefined)),
        )
        if (!next) return undefined
        const [, duration] = next
        attempt++
        if (input.cause.reason._tag === "Timeout") timeouts++
        const withinTimeoutBudget = config?.maxAttempts !== undefined || timeouts <= MAX_TIMEOUT_RETRIES
        return {
          attempt,
          delay: Math.ceil(Duration.toMillis(duration)),
          retry: input.retry && withinTimeoutBudget,
        }
      })
  })

export const policy = makePolicy()

/** Retry a buffered model call from scratch; failed attempts never contribute to its returned output. */
export const retry = <A, R>(effect: Effect.Effect<A, AIError, R>, config?: Provider.Retry) =>
  Effect.gen(function* () {
    const decide = yield* makePolicy(config)
    while (true) {
      const result = yield* Effect.result(effect)
      if (result._tag === "Success") return result.success
      const decision = yield* decide({ cause: result.failure, retry: result.failure.isRetryable })
      if (!decision?.retry) return yield* result.failure
      yield* Effect.sleep(Duration.millis(decision.delay))
    }
  })

// One-shot generations (stateless text, images, decisions) can be billed per attempt, so they retry only failures
// the provider never ran, a few times, with the same backoff and retry-after handling.
const ONE_SHOT_RETRIES = 3
// Only codes that fail before a connection exists: a dropped interface or route can also fail a response already being read.
const NOT_SENT_CODES = new Set(["ECONNREFUSED", "ENOTFOUND", "EAI_AGAIN"])

const notRun = (error: AIError) => {
  if (error.reason.http !== undefined && error.reason.http.status >= 400) {
    const hint = error.reason.http.headers["x-should-retry"]
    if (hint === "true" || hint === "false") return hint === "true"
  }
  const reason = error.reason
  if (reason._tag === "RateLimit") return true
  if (reason._tag === "Provider") return reason.http?.status === 503 || reason.http?.status === 529
  if (reason._tag === "Network")
    return reason.delivery === "not-sent" || (reason.code !== undefined && NOT_SENT_CODES.has(reason.code))
  return false
}

/** Retry a one-shot call only when the provider clearly didn't run it: rate limits, overload, unreachable hosts. */
export const retryOneShot = <A, R>(effect: Effect.Effect<A, AIError, R>) =>
  Effect.gen(function* () {
    const decide = yield* policy
    let retries = 0
    while (true) {
      const result = yield* Effect.result(effect)
      if (result._tag === "Success") return result.success
      const decision = yield* decide({ cause: result.failure, retry: notRun(result.failure) })
      if (!decision?.retry || retries++ >= ONE_SHOT_RETRIES) return yield* result.failure
      yield* Effect.sleep(Duration.millis(decision.delay))
    }
  })
