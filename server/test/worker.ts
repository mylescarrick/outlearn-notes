import { afterAll } from "bun:test"
import { Glob } from "bun"
import { Client, StreamableHTTPClientTransport } from "@modelcontextprotocol/client"
import { Miniflare, Response as MFResponse } from "miniflare"
import { statSync } from "node:fs"
import { join } from "node:path"
import type { CommitPolicy } from "../src/env"

// The built Worker in workerd, with local D1, R2, KV, Durable Objects and
// Artifacts (which runs a real git server), driven over HTTP like a client.

const pkg = join(import.meta.dir, "..")
const out = join(pkg, ".cloudflare/output/v1/workers/default")

const mtime = (path: string) => statSync(path, { throwIfNoEntry: false })?.mtimeMs ?? 0
const newestSource = Math.max(
  ...[...new Glob("src/**/*").scanSync({ cwd: pkg, absolute: true })].map(mtime),
  ...["cloudflare.config.ts", "vite.config.ts", "package.json"].map((f) => mtime(join(pkg, f))),
)
if (mtime(`${out}/bundle/index.js`) < newestSource) {
  const build = Bun.spawnSync(["bunx", "cf", "build"], {
    cwd: pkg,
    env: { ...process.env, CF_QUIET: "1" },
  })
  if (build.exitCode !== 0) throw new Error(`cf build failed\n${build.stderr.toString()}`)
}

type Binding = { type: string; value?: unknown }
const built = (await Bun.file(`${out}/worker.config.json`).json()) as {
  env: Record<string, Binding>
  compatibilityDate: string
  compatibilityFlags: Array<string>
  manifest: { mainModule: string }
} & Record<string, unknown>
const modules: Record<string, { type: "esm"; contents: string }> = {}
for (const file of new Glob("**/*.js").scanSync(`${out}/bundle`)) {
  modules[file] = { type: "esm", contents: await Bun.file(`${out}/bundle/${file}`).text() }
}

// Stands in for Workers AI: a request to the assistant is its own script, as
// JSON {calls: [[tool, args]…], answer}. It makes those tool calls one at a
// time, then answers. `{fail: true}` is refused, and `{heard: true}` answers
// with what the person and the app have said in the conversation so far.
const FAKE_AI = `
import { WorkerEntrypoint } from "cloudflare:workers"
const text = (c) => typeof c === "string" ? c : c.map((p) => p.text ?? "").join("")
export default { fetch: () => new Response("fake") }
export class FakeAI extends WorkerEntrypoint {
  async run(model, input) {
    const at = input.messages.findLastIndex((m) => m.role === "user")
    const script = JSON.parse(text(input.messages[at].content))
    if (script.question && Array.isArray(script.pages)) {
      script.answer = JSON.stringify({ messages: input.messages, tools: input.tools?.length ?? 0 })
    }
    if (script.fail) return Response.json({ errors: [{ message: "refused" }] }, { status: 400 })
    if (script.wait) await new Promise((r) => setTimeout(r, script.wait))
    const done = input.messages.slice(at).filter((m) => m.role === "tool").length
    const call = script.calls?.[done]
    const delta = call
      ? { role: "assistant", tool_calls: [{ index: 0, id: "call-" + at + "-" + done, type: "function",
          function: { name: call[0], arguments: JSON.stringify(call[1]) } }] }
      : { role: "assistant", content: script.heard
          ? input.messages.slice(0, at).filter((m) => m.role === "user").map((m) => text(m.content)).join("\\n")
          : script.toolResult ? text(input.messages.at(-1).content)
          : script.context ? input.messages.filter((m) => m.role === "system").map((m) => text(m.content)).join("\\n")
          : script.answer ?? "Done." }
    const chunks = [{ delta, index: 0 }, { delta: {}, index: 0, finish_reason: call ? "tool_calls" : "stop" }]
    const tail = script.usage ? "data: " + JSON.stringify({ choices: [], usage: script.usage }) + "\\n\\n" : ""
    const body = chunks.map((c) => "data: " + JSON.stringify({ id: "x", model, object: "chat.completion.chunk", choices: [c] }) + "\\n\\n").join("") + tail + "data: [DONE]\\n\\n"
    return new Response(body, { headers: { "content-type": "text/event-stream" } })
  }
}`

// Only in alarm tests. Give the Assistant a translated wall clock, leaving
// OAuth and the Space on real time. Move an already armed workerd alarm by
// the same offset; never invoke a job or create a wake if none was armed.
const CLOCK = `
import { AsyncLocalStorage } from "node:async_hooks"
import { Assistant as Base } from "./${built.manifest.mainModule}"
export { default, Space } from "./${built.manifest.mainModule}"
const offset = new AsyncLocalStorage()
const RealDate = Date
globalThis.Date = class extends RealDate {
  static now() { return RealDate.now() + (offset.getStore() ?? 0) }
  constructor(...args) { super(...(args.length ? args : [Date.now()])) }
}
export class Assistant extends Base {
  shift = 0
  constructor(ctx, env) {
    super(ctx, env)
    const s = ctx.storage
    const set = s.setAlarm.bind(s), get = s.getAlarm.bind(s)
    s.setAlarm = at => set(Number(at) - this.shift)
    s.getAlarm = async () => {
      const at = await get()
      return at === null ? null : at + this.shift
    }
    const alarm = this.alarm // installed by Lifecycle
    Object.defineProperty(this, "alarm", { value: () => offset.run(this.shift, async () => {
      const at = Date.now()
      await alarm()
      await env.FIRED.fetch("https://alarm.test", {
        method: "POST", body: JSON.stringify({ at, next: await s.getAlarm() })
      })
    }) })
  }
  ask(...args) { return offset.run(this.shift, () => super.ask(...args)) }
  personal(...args) { return offset.run(this.shift, () => super.personal(...args)) }
  async clock(now) {
    const s = this.ctx.storage
    const at = await s.getAlarm()
    if (now !== undefined) {
      this.shift = now - RealDate.now()
      if (at !== null) await s.setAlarm(at)
    }
    return at
  }
}`

export type AlarmWake = { at: number; next: number | null }

export async function startWorker(
  options: {
    policy?: Partial<CommitPolicy>
    onAlarm?: (event: AlarmWake) => void
  } = {},
) {
  const port = 20000 + Math.floor(Math.random() * 20000)
  const origin = `http://127.0.0.1:${port}`
  const env: Record<string, Binding> = {
    ...built.env,
    PUBLIC_URL: { type: "text", value: origin },
    RELEASE_REVISION: { type: "text", value: "test-revision" },
    URL_SIGNING_KEY: {
      type: "text",
      value: btoa(String.fromCharCode(...crypto.getRandomValues(new Uint8Array(32)))),
    },
    DEV_LOGIN_EMAIL: { type: "text", value: "myles@example.com,sam@example.com" },
    AI: { type: "worker", worker: "fake-ai", exportName: "FakeAI" } as Binding,
    COMMIT_POLICY: {
      type: "json",
      value: { ...(built.env.COMMIT_POLICY!.value as CommitPolicy), ...options.policy },
    },
  }
  const manifest = { mainModule: built.manifest.mainModule, modules: { ...modules } }
  const { onAlarm } = options
  if (onAlarm) {
    manifest.mainModule = "clock.js"
    manifest.modules["clock.js"] = { type: "esm", contents: CLOCK }
    env.FIRED = {
      type: "fetcher",
      async handler(request: Request) {
        onAlarm((await request.json()) as AlarmWake)
        return new MFResponse(null)
      },
    } as Binding
  }
  const mf = new Miniflare({
    host: "127.0.0.1",
    port,
    workers: [
      {
        config: {
          ...built,
          // Only the stand-in for Workers AI is called over RPC with a signal.
          compatibilityFlags: [...built.compatibilityFlags, "enable_abortsignal_rpc"],
          env,
          manifest,
        },
      } as never,
      {
        config: {
          name: "fake-ai",
          compatibilityDate: built.compatibilityDate,
          compatibilityFlags: ["enable_abortsignal_rpc"],
          exports: { FakeAI: { type: "worker" } },
          env: {},
          manifest: {
            mainModule: "ai.js",
            modules: { "ai.js": { type: "esm", contents: FAKE_AI } },
          },
        },
      } as never,
    ],
  })
  afterAll(() => mf.dispose())
  const db = await mf.getD1Database("DB")
  for (const file of [...new Glob("migrations/*.sql").scanSync({ cwd: pkg })].sort()) {
    const sql = (await Bun.file(join(pkg, file)).text()).replace(/--.*$/gm, "")
    await db.batch(
      sql
        .split(";")
        .filter((s) => s.trim())
        .map((s) => db.prepare(s)),
    )
  }
  // Only the scripted model. Leave calls without usage fully reserved.
  await db.prepare("INSERT INTO ai_budget (id, limit_cents) VALUES (1, 10000)").run()
  await mf.ready
  const fetch = (input: string | URL | Request, init?: RequestInit) => globalThis.fetch(input, init)
  return { mf, db, fetch, origin }
}

const b64url = (bytes: Uint8Array) =>
  btoa(String.fromCharCode(...bytes))
    .replace(/\+/g, "-")
    .replace(/\//g, "_")
    .replace(/=+$/, "")

// The whole OAuth flow a client runs: register, authorize (as the dev login),
// approve, and exchange the code. Returns the access token.
export async function signIn(
  origin: string,
  email?: string,
  redirect = "http://127.0.0.1:9999/callback",
  personal = false,
) {
  const reg = await fetch(`${origin}/register`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      client_name: "Test client",
      redirect_uris: [redirect],
      token_endpoint_auth_method: "none",
    }),
  })
  if (!reg.ok) throw new Error(`register: ${reg.status} ${await reg.text()}`)
  const { client_id } = (await reg.json()) as { client_id: string }
  const verifier = b64url(crypto.getRandomValues(new Uint8Array(32)))
  const challenge = b64url(
    new Uint8Array(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier))),
  )
  const query = new URLSearchParams({
    response_type: "code",
    client_id,
    redirect_uri: redirect,
    state: "s1",
    code_challenge: challenge,
    code_challenge_method: "S256",
    resource: `${origin}/mcp`,
    ...(personal ? { scope: "guillam:personal" } : {}),
    ...(email ? { login_hint: email } : {}),
  })
  const authorize = `${origin}/authorize?${query}`
  const consent = await fetch(authorize)
  if (consent.status !== 200)
    throw new Error(`authorize: ${consent.status} ${await consent.text()}`)
  // Browsers apply form-action to the redirect after Allow, so the client's
  // origin must be in it, or its scheme when it's a native app's own.
  const csp = consent.headers.get("content-security-policy") ?? ""
  const { origin: client, protocol } = new URL(redirect)
  if (!csp.includes(`form-action 'self' ${client === "null" ? protocol : client};`)) {
    throw new Error(`consent page form-action blocks the redirect: ${csp}`)
  }
  const approved = await fetch(authorize, {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded", origin },
    body: personal ? "decision=personal" : "decision=allow",
    redirect: "manual",
  })
  const location = approved.headers.get("location")
  if (approved.status !== 302 || !location)
    throw new Error(`approve: ${approved.status} ${await approved.text()}`)
  const code = new URL(location).searchParams.get("code")!
  const token = await fetch(`${origin}/token`, {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      grant_type: "authorization_code",
      code,
      redirect_uri: redirect,
      client_id,
      code_verifier: verifier,
      resource: `${origin}/mcp`,
    }).toString(),
  })
  if (!token.ok) throw new Error(`token: ${token.status} ${await token.text()}`)
  return ((await token.json()) as { access_token: string }).access_token
}

// An MCP client signed in with the token.
export async function mcpClient(origin: string, token: string) {
  const client = new Client({ name: "test", version: "0" })
  const transport = new StreamableHTTPClientTransport(new URL(`${origin}/mcp`), {
    fetch: (input, init) => {
      const headers = new Headers(init?.headers as Record<string, string> | undefined)
      headers.set("authorization", `Bearer ${token}`)
      return globalThis.fetch(input, { ...init, headers })
    },
  })
  await client.connect(transport)
  const call = async (name: string, args: Record<string, unknown> = {}) => {
    const result = (await client.callTool({ name, arguments: args })) as {
      content: Array<{ type: string; text?: string; data?: string; mimeType?: string }>
      isError?: boolean
    }
    const text = result.content.find((c) => c.type === "text")?.text ?? ""
    if (result.isError) throw new Error(text)
    return { json: JSON.parse(text) as any, content: result.content }
  }
  return { client, call }
}
