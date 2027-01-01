import { env } from "cloudflare:workers"
import { DynamicWorkerExecutor, normalizeCode, type ResolvedProvider } from "@cloudflare/codemode"
import { defineTool, type ToolRegistration } from "@earendil-works/pi-durable"
import { obj, str } from "@earendil-works/pi-schema"
import type { Operations } from "./ops"

const CALLS = 12
const RESULT = 8_000
const TIMEOUT = 5_000

// These closures are the entire bridge back to Notes. Never pass the Worker
// bindings, the operations object or Pi's registry to the sandbox.
function reads(ops: Operations): ResolvedProvider {
  let calls = 0
  let remaining = 100_000
  const deadline = Date.now() + TIMEOUT
  const read = (run: (arg: unknown) => Promise<unknown>) => async (arg: unknown) => {
    // Charge before awaiting: the script can run its calls concurrently.
    if (++calls > CALLS || Date.now() > deadline) throw new Error("Read limit reached.")
    const data = await run(arg).catch(() => {
      // Don't forward internal errors from storage or other bindings.
      throw new Error("Could not read the requested personal notes. Check the argument.")
    })
    remaining -= JSON.stringify(data).length
    if (remaining < 0) throw new Error("Too much note data. Read fewer pages.")
    return data
  }
  return {
    name: "notes",
    // The executor otherwise collects console output and sends it back via RPC.
    prelude:
      "console.log = console.info = console.debug = console.warn = console.error = () => {};",
    fns: {
      search: read(async (query) => {
        if (typeof query !== "string" || query.length > 200 || !query.trim()) throw new Error()
        const hits = await ops.search(query, "personal", 10)
        return hits.map(({ id, title, snippet }) => ({ page: id, title, snippet }))
      }),
      readPage: read(async (page) => {
        if (typeof page !== "string" || !/^pg_[a-z0-9]{8}$/.test(page)) throw new Error()
        const p = await ops.readPage("personal", page)
        return {
          page: p.id,
          title: p.title,
          updated: p.updatedAt,
          markdown: p.markdown.slice(0, 20_000),
          truncated: p.markdown.length > 20_000,
        }
      }),
      listTodos: read(async (done = false) => {
        if (typeof done !== "boolean") throw new Error()
        const items = []
        for (const space of await ops.listTodos("personal", done)) {
          for (const p of space.pages) {
            for (const t of p.todos) {
              if (items.length === 200) return { items, truncated: true }
              items.push({
                page: p.id,
                title: p.title,
                todo: t.id,
                text: t.text,
                parent: t.parent,
                notes: t.notes?.text,
                ticked: t.checked,
              })
            }
          }
        }
        return { items, truncated: false }
      }),
    },
  }
}

export function codeMode(ops: Operations): ToolRegistration[] {
  if (!env.LOADER) return []
  const executor = new DynamicWorkerExecutor({
    loader: env.LOADER,
    globalOutbound: null,
    timeout: TIMEOUT,
    limits: { cpuMs: 100, subRequests: 20 },
  })
  return [
    defineTool({
      name: "code_mode",
      description: `Compare, filter or count across personal notes in one read-only JavaScript call. No network. Pass an async arrow function, e.g. async () => (await notes.listTodos()).items.map(t => t.page). Return a small JSON value including source page IDs, not console output. Up to ${CALLS} calls total:
await notes.search(query) → up to 10 {page,title,snippet} matches for all words
await notes.readPage(page) → {page,title,updated,markdown,truncated} by page ID
await notes.listTodos(done=false) → {items: [{page,title,todo,text,parent?,notes?,ticked}],truncated}; parent is a to-do ID. true includes completed items`,
      parameters: obj({ code: str({ minLength: 1, maxLength: 6_000 }) }),
      replay: "safe",
      executionMode: "sequential",
      callers: ["model"],
      async execute({ code }) {
        const fail = (text: string) => ({
          output: [{ type: "text" as const, text }],
          isError: true,
        })
        let timer: ReturnType<typeof setTimeout> | undefined
        try {
          // Serialize in the sandbox, not on the Assistant's CPU. Check the
          // size again on the host and never forward logs to the conversation.
          const script = `async () => {
            const text = JSON.stringify(await (${normalizeCode(code)})());
            if (text === undefined) throw new Error("Return a JSON value.");
            if (text.length > ${RESULT}) throw new Error("Result too large. Return fewer items.");
            return text;
          }`
          // The SDK's timer runs inside the sandbox. Bound Pi's wait separately.
          const response = await Promise.race([
            executor.execute(script, [reads(ops)]),
            new Promise<null>((resolve) => {
              timer = setTimeout(() => resolve(null), TIMEOUT)
            }),
          ])
          if (!response) return fail("Execution timed out.")
          const { result, error } = response
          if (typeof error === "string") return fail(error.slice(0, 400))
          if (typeof result !== "string" || result.length > RESULT) return fail("Invalid result.")
          return { output: [{ type: "text", text: result }] }
        } catch {
          return fail("Code Mode could not run this script. Try a smaller calculation.")
        } finally {
          clearTimeout(timer)
        }
      },
    }),
  ]
}
