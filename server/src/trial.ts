import type { UserProps } from "./env"

export const TRIAL_EMAIL = "guillam-trial@example.invalid"
export const TRIAL_ORIGIN = "http://localhost:5173"

// At US$0.30/M in and $1.20/M out, even counting the full context as input
// on *every* attempt: 50 × (1,048,576 × 0.30 + 4,096 × 1.20) / 1M = $15.9744.
// Never reclaim a reservation, even on a timeout, abort or missing usage.
const MODEL = "@cf/deepseek-ai/deepseek-v4.1-flash-1214"
const ATTEMPTS = 50
const OUTPUT = 4096

// Published rates in nanodollars. Only discount explicit cache hits, never
// reservations. This excludes account allowances and isn't an invoice.
const usd = (prompt: number, completion: number, cached = 0) =>
  ((prompt - cached) * 300 + cached * 6 + completion * 1200) / 1_000_000_000
const empty = { knownAttempts: 0, promptTokens: 0, cachedPromptTokens: 0, completionTokens: 0 }

export function trialUsage(storage: DurableObjectStorage) {
  const attempts = storage.kv.get<number>("trialAttempts") ?? 0
  const totals = storage.kv.get<typeof empty>("trialUsage") ?? empty
  return {
    attempts,
    limit: ATTEMPTS,
    ...totals,
    unknownAttempts: attempts - totals.knownAttempts,
    uncachedPromptTokens: totals.promptTokens - totals.cachedPromptTokens,
    totalTokens: totals.promptTokens + totals.completionTokens,
    estimatedCostUsd: usd(totals.promptTokens, totals.completionTokens, totals.cachedPromptTokens),
    reservedCostUsd: usd(attempts * 1_048_576, attempts * OUTPUT),
  }
}

type Usage = {
  prompt_tokens: number
  completion_tokens: number
  total_tokens?: number
  prompt_tokens_details?: { cached_tokens?: number }
  prompt_cache_hit_tokens?: number
  cached_tokens?: number
}

function record(kv: SyncKvStorage, usage?: Usage) {
  if (!usage) return
  const { prompt_tokens: prompt, completion_tokens, total_tokens } = usage
  const cached =
    usage.prompt_tokens_details?.cached_tokens ??
    usage.prompt_cache_hit_tokens ??
    usage.cached_tokens ??
    0
  if (
    ![prompt, completion_tokens, cached, total_tokens ?? 0].every(Number.isSafeInteger) ||
    prompt < 0 ||
    completion_tokens < 0 ||
    cached < 0 ||
    cached > prompt
  )
    return
  // Pi also counts reasoning included in total_tokens but not completion_tokens.
  const completion = Math.max(completion_tokens, (total_tokens ?? 0) - prompt)
  const totals = kv.get<typeof empty>("trialUsage") ?? empty
  kv.put("trialUsage", {
    knownAttempts: totals.knownAttempts + 1,
    promptTokens: totals.promptTokens + prompt,
    cachedPromptTokens: totals.cachedPromptTokens + cached,
    completionTokens: totals.completionTokens + completion,
  })
}

// Keep the raw bytes flowing to Pi. Only record one cumulative usage tail
// at normal EOF; per-delta counts, cancelled and broken streams don't count.
function metered(response: Response, kv: SyncKvStorage) {
  if (!response.ok || !response.body) return response
  const sse = response.headers.get("content-type")?.includes("text/event-stream")
  const decoder = new TextDecoder()
  let pending = ""
  let usage: Usage | undefined
  function read(event: string) {
    const data = sse
      ? event
          .split(/\r?\n/)
          .filter((line) => line.startsWith("data:"))
          .map((line) => line.slice(5))
          .join("\n")
          .trim()
      : event
    if (!data || data === "[DONE]") return
    try {
      const json = JSON.parse(data)
      const chunk = json?.result ?? json
      // Verify tool selection without logging arguments, prompts or replies.
      for (const choice of chunk?.choices ?? []) {
        const message = choice.delta ?? choice.message
        for (const call of message?.tool_calls ?? []) {
          const name = call.function?.name
          if (typeof name === "string" && /^[a-z_]{1,50}$/.test(name))
            console.log(JSON.stringify({ event: "trial_tool", name }))
        }
      }
      if (sse && chunk?.choices?.length) return
      if (chunk?.usage) usage = chunk.usage
    } catch {
      // An unrecognised event must not break the model response.
    }
  }
  const body = response.body.pipeThrough(
    new TransformStream<Uint8Array, Uint8Array>({
      transform(chunk, controller) {
        pending += decoder.decode(chunk, { stream: true })
        if (sse) {
          const events = pending.split(/\r?\n\r?\n/)
          pending = events.pop()!
          events.forEach(read)
        }
        controller.enqueue(chunk)
      },
      flush() {
        read(pending + decoder.decode())
        record(kv, usage)
      },
    }),
  )
  return new Response(body, response)
}

type TrialEnv = {
  PUBLIC_URL: string
  DEV_LOGIN_EMAIL?: string | undefined
  AI_TRIAL?: string | undefined
}

// Wrap the one binding used by both Pi and delegated reviews. The reserved
// dev login must never reach an uncapped binding, even after a dev restart.
export function trialBinding(binding: Ai, storage: DurableObjectStorage, env: TrialEnv): Ai {
  const { kv } = storage
  if (
    !env.AI_TRIAL &&
    !env.DEV_LOGIN_EMAIL?.toLowerCase().split(",").includes(TRIAL_EMAIL) &&
    (env.PUBLIC_URL !== TRIAL_ORIGIN || kv.get<UserProps>("user")?.email !== TRIAL_EMAIL)
  )
    return binding

  // agents/models/pi-ai calls run(model, chat input, raw response options).
  // Expose no other inference paths (not even fetch); forward just one chat
  // completion, not arbitrary headers, batch requests, n or gateway retries.
  return {
    async run(model: string, input: Record<string, unknown>, options?: AiOptions) {
      if (
        env.AI_TRIAL !== "1" ||
        env.PUBLIC_URL !== TRIAL_ORIGIN ||
        env.DEV_LOGIN_EMAIL !== TRIAL_EMAIL ||
        kv.get<UserProps>("user")?.email !== TRIAL_EMAIL
      )
        throw new Error("Workers AI trial requires the single synthetic local user.")
      if (model !== MODEL || !Array.isArray(input.messages))
        throw new Error("Unexpected Workers AI trial model or request.")
      const requested = input.max_tokens
      const max_tokens =
        typeof requested === "number" && Number.isInteger(requested) && requested > 0
          ? Math.min(requested, OUTPUT)
          : OUTPUT

      // Synchronous SQLite-backed KV: no yield between check and reservation.
      // Wait for durability before sending anything billable to the binding.
      const used = kv.get<number>("trialAttempts") ?? 0
      if (!Number.isInteger(used) || used < 0 || used >= ATTEMPTS)
        throw new Error("Workers AI trial budget exhausted.")
      kv.put("trialAttempts", used + 1)
      await storage.sync()
      console.log(JSON.stringify({ event: "trial_attempt", attempt: used + 1, max_tokens }))
      const response = await binding.run(
        model,
        {
          messages: input.messages,
          tools: input.tools,
          stream: true,
          stream_options: { include_usage: true },
          max_tokens,
        },
        {
          gateway: { id: "default", collectLog: false, retries: { maxAttempts: 1 } },
          returnRawResponse: true,
          ...(options?.signal && { signal: options.signal }),
        },
      )
      return response instanceof Response ? metered(response, kv) : response
    },
  } as unknown as Ai
}
