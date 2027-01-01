import { expect, test } from "bun:test"
import { createAI } from "agents/models/pi-ai"
import { inferenceBinding, trialUsage, TRIAL_EMAIL, TRIAL_ORIGIN } from "../src/inference"

const model = "@cf/deepseek-ai/deepseek-v4.1-flash-1214"
const env = {
  PUBLIC_URL: TRIAL_ORIGIN,
  DEV_LOGIN_EMAIL: TRIAL_EMAIL,
  AI_TRIAL: "1",
  DB: {} as D1Database,
}
const chat = { messages: [{ role: "user" as const, content: "Compare", timestamp: 1 }] }

function fixture(reply?: () => Response) {
  const kv = new Map<string, unknown>([["user", { email: TRIAL_EMAIL }]])
  const storage = {
    kv: { get: kv.get.bind(kv), put: kv.set.bind(kv) },
    async sync() {},
  } as unknown as DurableObjectStorage
  const calls: Array<{ model: string; input: Record<string, unknown>; options: AiOptions }> = []
  const binding = {
    async run(model: string, input: Record<string, unknown>, options: AiOptions) {
      calls.push({ model, input, options })
      if (reply) return reply()
      return Response.json({
        choices: [
          { index: 0, message: { role: "assistant", content: "OK" }, finish_reason: "stop" },
        ],
      })
    },
  } as unknown as Ai
  return { kv, storage, calls, binding, trial: () => inferenceBinding(binding, storage, env) }
}

test("only the explicitly enabled single synthetic local user can run a trial", async () => {
  const { kv, binding, storage, calls, trial } = fixture()
  const elsewhere = { PUBLIC_URL: "https://example.invalid" }
  for (const config of [
    { ...elsewhere, DB: env.DB },
    { ...env, ...elsewhere },
    { ...env, DEV_LOGIN_EMAIL: `${TRIAL_EMAIL},other@example.invalid` },
    { ...env, AI_TRIAL: undefined },
    // A job wakes after restarting cf dev without either trial setting.
    { PUBLIC_URL: TRIAL_ORIGIN, DEV_LOGIN_EMAIL: "other@example.invalid", DB: env.DB },
  ]) {
    await expect(inferenceBinding(binding, storage, config).run(model, chat)).rejects.toThrow(
      /synthetic/,
    )
  }
  await expect(trial().run("other", chat)).rejects.toThrow(/model/)
  await expect(trial().run(model, { requests: [chat] })).rejects.toThrow(/request/)
  kv.set("user", { email: "other@example.invalid" })
  await expect(trial().run(model, chat)).rejects.toThrow(/synthetic/)
  expect(calls).toHaveLength(0)
})

test("Pi and reviews share the cap, including calls without max_tokens or returned usage", async () => {
  const { trial, calls, storage, kv } = fixture()
  kv.set("trialAttempts", 47)
  const ai = createAI({ binding: trial(), collectLog: false })
  const signal = new AbortController().signal
  expect((await ai.completeSimple(ai(model), chat)).stopReason).toBe("stop")
  expect((await ai.completeSimple(ai(model), chat, { maxTokens: 9000 })).stopReason).toBe("stop")
  expect((await ai.complete(ai(model), chat, { maxTokens: 1200, signal })).stopReason).toBe("stop")
  expect(calls.map((c) => c.input.max_tokens)).toEqual([4096, 4096, 1200])
  expect(calls[2]!.options.signal).toBe(signal)
  expect((await ai.complete(ai(model), chat)).stopReason).toBe("error")
  expect(calls).toHaveLength(3)
  expect(trialUsage(storage)).toMatchObject({
    attempts: 50,
    limit: 50,
    unknownAttempts: 50,
    reservedCostUsd: 15.9744,
  })
})

test("concurrent attempts reserve before I/O and cannot smuggle retries or extra outputs", async () => {
  const { trial, storage, calls, kv } = fixture()
  kv.set("trialAttempts", 47)
  const gate = Promise.withResolvers<void>()
  storage.sync = () => gate.promise
  const input = { ...chat, tools: [{ type: "function" }], n: 5, max_completion_tokens: 100_000 }
  const pending = Array.from({ length: 3 }, () =>
    trial().run(model, input, { gateway: { id: "other", retries: { maxAttempts: 5 } } }),
  )
  await expect(trial().run(model, chat)).rejects.toThrow(/exhausted/)
  expect(calls).toHaveLength(0)
  gate.resolve()
  await Promise.all(pending)
  expect(calls).toHaveLength(3)
  expect(calls[0]!.input).toEqual({
    messages: chat.messages,
    tools: input.tools,
    stream: true,
    stream_options: { include_usage: true },
    max_tokens: 4096,
  })
  expect(calls[0]!.options).toEqual({
    gateway: { id: "default", collectLog: false, retries: { maxAttempts: 1 } },
    returnRawResponse: true,
  })
})

test("a failed flush cannot send; retries and recreating the binding cannot refund calls", async () => {
  const { storage, trial, calls, binding, kv } = fixture()
  kv.set("trialAttempts", 47)
  storage.sync = async () => {
    throw new Error("disk")
  }
  await expect(trial().run(model, chat)).rejects.toThrow("disk")
  expect(calls).toHaveLength(0)
  storage.sync = async () => {}
  let attempts = 0
  binding.run = async () => {
    attempts++
    throw new Error("timeout")
  }
  for (let i = 0; i < 2; i++) await expect(trial().run(model, chat)).rejects.toThrow("timeout")
  await expect(trial().run(model, chat)).rejects.toThrow(/exhausted/)
  expect(attempts).toBe(2)
  expect(trialUsage(storage).unknownAttempts).toBe(50)
})

test("JSON and Workers AI event streams count one cumulative usage tail each across restarts", async () => {
  const usage = {
    prompt_tokens: 100,
    completion_tokens: 10,
    prompt_tokens_details: { cached_tokens: 40 },
  }
  const message = { role: "assistant", content: "Synthetic text" }
  const events = [
    { choices: [{ index: 0, delta: message }], usage },
    { choices: [{ index: 0, delta: {}, finish_reason: "stop" }], usage },
    { choices: [] },
    {
      response: "",
      usage: {
        prompt_tokens: 200,
        prompt_cache_hit_tokens: 80,
        completion_tokens: 12,
        total_tokens: 220,
      },
    },
  ]
  const sse =
    events.map((e) => `data: ${JSON.stringify(e)}\r\n\r\n`).join("") + "data: [DONE]\r\n\r\n"
  const replies = [
    Response.json({ choices: [{ index: 0, message, finish_reason: "stop" }], usage }),
    new Response(
      new ReadableStream({
        start(controller) {
          const bytes = new TextEncoder().encode(sse)
          for (let i = 0; i < bytes.length; i += 7) controller.enqueue(bytes.slice(i, i + 7))
          controller.close()
        },
      }),
      { headers: { "content-type": "text/event-stream" } },
    ),
  ]
  const { trial, storage, kv } = fixture(() => replies.shift()!)
  for (const count of [1, 2]) {
    const ai = createAI({ binding: trial(), collectLog: false })
    const answer = await ai.complete(ai(model), chat)
    expect(answer.stopReason).toBe("stop")
    expect(answer.content[0]).toMatchObject({ text: message.content })
    expect(trialUsage(storage).knownAttempts).toBe(count)
  }
  expect(trialUsage(storage)).toEqual({
    attempts: 2,
    limit: 50,
    knownAttempts: 2,
    unknownAttempts: 0,
    promptTokens: 300,
    cachedPromptTokens: 120,
    uncachedPromptTokens: 180,
    completionTokens: 30,
    totalTokens: 330,
    estimatedCostUsd: 0.00009072,
    reservedCostUsd: 0.638976,
  })
  expect(JSON.stringify([...kv])).not.toContain(message.content)
})

test("in-flight, malformed and interrupted responses stay unknown; successful streams pass through unchanged", async () => {
  const body = `data: {"choices":[],"usage":{"prompt_tokens":5,"cached_tokens":2,"completion_tokens":3}}\n\ndata: [DONE]\n\n`
  const headers = { "content-type": "text/event-stream", "x-trial": "test" }
  const replies = [
    new Response(body, { headers }),
    new Response(body, { headers }),
    Response.json({ usage: { prompt_tokens: 3, completion_tokens: 1, cached_tokens: 4 } }),
    new Response("not-json"),
    new Response('data: {"choices":[{}],"usage":{"prompt_tokens":12,"completion_tokens":3}}\n\n', {
      headers,
    }),
  ]
  const { trial, storage } = fixture(() => replies.shift()!)
  const run = async () => (await trial().run(model, chat)) as unknown as Response
  const retained = await run()
  expect(trialUsage(storage).unknownAttempts).toBe(1)
  await (await run()).body!.cancel()
  for (let i = 0; i < 3; i++) await (await run()).text()
  expect(trialUsage(storage).unknownAttempts).toBe(5)
  expect(retained.headers.get("x-trial")).toBe("test")
  expect(await retained.text()).toBe(body)
  expect(trialUsage(storage)).toMatchObject({
    attempts: 5,
    knownAttempts: 1,
    unknownAttempts: 4,
    cachedPromptTokens: 2,
    totalTokens: 8,
  })
})
