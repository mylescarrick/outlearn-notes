import type { UserProps } from "./env"

export const TRIAL_EMAIL = "guillam-trial@example.invalid"
export const TRIAL_ORIGIN = "http://localhost:5173"

// At US$0.30/M in and $1.20/M out, even counting the full context as input
// on *every* attempt: 50 × (1,048,576 × 0.30 + 4,096 × 1.20) / 1M = $15.9744.
// Never reclaim a reservation, even on a timeout, abort or missing usage.
export const MODEL = "@cf/deepseek-ai/deepseek-v4.1-flash-1214"
const ATTEMPTS = 50
const OUTPUT = 4096
const CONTEXT = 1_048_576
export const PAUSED =
  "Paid AI is paused or has reached its spending limit. Notes and reminders still work."

// Published rates in nanodollars. Only discount explicit cache hits, never
// reservations. This excludes account allowances and isn't an invoice.
const nanos = (prompt: number, completion: number, cached = 0) =>
  (prompt - cached) * 300 + cached * 6 + completion * 1200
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
    estimatedCostUsd:
      nanos(totals.promptTokens, totals.completionTokens, totals.cachedPromptTokens) / 1e9,
    reservedCostUsd: nanos(attempts * CONTEXT, attempts * OUTPUT) / 1e9,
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

function tokens(usage?: Usage) {
  if (!usage) return
  const { prompt_tokens: prompt, completion_tokens, total_tokens } = usage
  const cached =
    usage.prompt_tokens_details?.cached_tokens ??
    usage.prompt_cache_hit_tokens ??
    usage.cached_tokens ??
    0
  if (
    ![prompt, completion_tokens, cached, total_tokens ?? 0].every(Number.isSafeInteger) ||
    prompt <= 0 ||
    prompt > CONTEXT ||
    (total_tokens !== undefined && total_tokens < prompt + completion_tokens) ||
    completion_tokens < 0 ||
    cached < 0 ||
    cached > prompt
  )
    return
  // Pi also counts reasoning included in total_tokens but not completion_tokens.
  const completion = Math.max(completion_tokens, (total_tokens ?? 0) - prompt)
  if (completion <= OUTPUT) return { prompt, completion, cached }
}

// Keep the raw bytes flowing to Pi. Only record one cumulative usage tail
// at normal EOF; per-delta counts, cancelled and broken streams don't count.
function metered(response: Response, kv: SyncKvStorage, bill?: { db: D1Database; id: string }) {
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
      for (const choice of bill ? [] : (chunk?.choices ?? [])) {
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
      async flush() {
        read(pending + decoder.decode())
        const count = tokens(usage)
        if (!count) return
        const { prompt, completion, cached } = count
        if (bill) {
          // Treat even cache hits as full-price. A lost settlement leaves
          // the reservation in place; never retry an already paid request.
          await bill.db
            .prepare("UPDATE ai_calls SET nanos = ?, settled = 1 WHERE id = ? AND settled = 0")
            .bind(nanos(prompt, completion), bill.id)
            .run()
            .catch(() => console.error("AI reservation retained: settlement failed"))
          return
        }
        const totals = kv.get<typeof empty>("trialUsage") ?? empty
        kv.put("trialUsage", {
          knownAttempts: totals.knownAttempts + 1,
          promptTokens: totals.promptTokens + prompt,
          cachedPromptTokens: totals.cachedPromptTokens + cached,
          completionTokens: totals.completionTokens + completion,
        })
      },
    }),
  )
  return new Response(body, response)
}

type InferenceEnv = {
  DB: D1Database
  PUBLIC_URL: string
  DEV_LOGIN_EMAIL?: string | undefined
  AI_TRIAL?: string | undefined
}

// Wrap the one binding used by both Pi and delegated reviews. The reserved
// dev login must never reach an uncapped binding, even after a dev restart.
export function inferenceBinding(
  binding: Ai,
  storage: DurableObjectStorage,
  env: InferenceEnv,
): Ai {
  const { kv } = storage

  // agents/models/pi-ai calls run(model, chat input, raw response options).
  // Expose no other inference paths (not even fetch); forward just one chat
  // completion, not arbitrary headers, batch requests, n or gateway retries.
  return {
    async run(model: string, input: Record<string, unknown>, options?: AiOptions) {
      const email = kv.get<UserProps>("user")?.email
      const trial =
        env.AI_TRIAL ||
        env.DEV_LOGIN_EMAIL?.toLowerCase().split(",").includes(TRIAL_EMAIL) ||
        email === TRIAL_EMAIL
      if (
        trial &&
        (env.AI_TRIAL !== "1" ||
          env.PUBLIC_URL !== TRIAL_ORIGIN ||
          env.DEV_LOGIN_EMAIL !== TRIAL_EMAIL ||
          email !== TRIAL_EMAIL)
      )
        throw new Error("Workers AI trial requires the single synthetic local user.")
      if (model !== MODEL || !Array.isArray(input.messages))
        throw new Error("Unexpected Workers AI model or request.")
      const requested = input.max_tokens
      const max_tokens =
        typeof requested === "number" && Number.isInteger(requested) && requested > 0
          ? Math.min(requested, OUTPUT)
          : OUTPUT

      let bill
      if (trial) {
        const used = kv.get<number>("trialAttempts") ?? 0
        if (!Number.isInteger(used) || used < 0 || used >= ATTEMPTS)
          throw new Error("Workers AI trial budget exhausted.")
        kv.put("trialAttempts", used + 1)
        await storage.sync()
        console.log(JSON.stringify({ event: "trial_attempt", attempt: used + 1, max_tokens }))
      } else {
        // One conditional write on D1's primary serialises admissions across
        // every Assistant. Neither a fresh account nor a restart resets it.
        bill = { db: env.DB, id: crypto.randomUUID() }
        const result = await env.DB.prepare(
          `INSERT INTO ai_calls (id, nanos)
          SELECT ?1, ?2 FROM ai_budget WHERE id = 1 AND
          (SELECT coalesce(sum(nanos), 0) FROM ai_calls) + ?2 <= limit_cents * 10000000`,
        )
          .bind(bill.id, nanos(CONTEXT, OUTPUT))
          .run()
        if (result.meta.changes !== 1) throw new Error(PAUSED)
      }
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
      return response instanceof Response ? metered(response, kv, bill) : response
    },
  } as unknown as Ai
}
