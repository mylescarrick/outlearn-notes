import { env } from "cloudflare:workers"
import { z } from "zod"
import type { Assistant } from "./assistant"
import { BadInput, Forbidden, Missing, NOTES_LIMIT, type Operations } from "./ops"
import { strip } from "./mcp"
import type { Mark, Text } from "./rich"
import { CONFLICT } from "./space"

// The app's HTTP JSON API, as thin as the MCP tools. It lives under
// /mcp/api/ because OAuth access tokens are bound to the /mcp resource,
// which covers the paths below it; the app signs in exactly as an MCP client
// does.
//
//   GET   /mcp/api/me                                  the signed-in user
//   GET   /mcp/api/spaces                              Spaces, with the caller's role
//   GET   /mcp/api/spaces/<space>/pages                the Space's page list (?archived=1: and archived ones)
//   POST  /mcp/api/spaces/<space>/pages                create a page {path, title, markdown?}
//   GET   /mcp/api/spaces/<space>/pages/<id or path>   one page, parsed into blocks, with its to-dos
//   PATCH /mcp/api/spaces/<space>/pages/<id or path>   block edits {edits, title?, format?, force?, path?, archived?}
//   GET   /mcp/api/todos                               open to-dos by Space and page (?done=1: all)
//   POST  /mcp/api/todos                               add one {text, marks?, notes?, id?, space?, page? | topic?, parent?, parentExpect?}
//   PATCH /mcp/api/todos                               change one {space, page, todo, expect, checked?, under?, text?, marks?, level?, parent?, parentExpect?, notes?, expectNotes?}
//   POST  /mcp/api/todos/delete                        delete one {space, page, todo, expect, expectNotes?, under?}
//   GET   /mcp/api/search?q=<words>                    pages whose text has the words, in every Space (&space=: one)
//   POST  /mcp/api/spaces/<space>/versions             commit your pending edits {message?}
//   POST  /mcp/api/spaces/<space>/attachments          an upload URL {filename, contentType, page?}
//   GET   /mcp/api/spaces/<space>/attachments/<id>     an attachment and a download URL
//   GET   /mcp/api/assistant                           private history, follow-ups, memory and brief
//   POST  /mcp/api/assistant/review                    propose, decide, edit memory or toggle brief
//   POST  /mcp/api/assistant                           ask your assistant {id, text}
//   GET   /mcp/api/assistant/<id>                      a request and how it went
//   POST  /mcp/api/assistant/<id>/undo                 take back a request's changes
//
// A `path` moves the page and the pages under it there, before any edits.
// `archived` archives it with the pages under it, or restores it with the
// pages archived with it, after them.
//
// Writes answer with the page as GET reads it, so the app has the new block
// IDs. An edit whose `expect` no longer matches its block answers 409. An
// insert's `id` is its first block's, made by the app: inserting the same one
// twice inserts it once.
//
// A new to-do goes to the personal Space's To-dos page unless it names a
// Space, a page or a topic (a top-level page's title, made if it's new). Its
// `id` is the block's, made by the app: adding the same one twice adds it once.
//
// `under: true` ticks or deletes the to-dos under one with it; without it, those
// under a deleted one move up. `notes` are {text, marks?}, or null for none.
// On edit, when they've changed from `expectNotes`, both are kept, the new ones
// below. Delete requires matching `expectNotes` (default empty) and won't
// cascade through children with notes. Delete those individually first. A
// to-do on a simple page that's given notes or a place makes the page rich, and
// the answer's `todo` is its new ID.
//
// An assistant request's `id` is made by the app too, so sending it again never
// runs it twice. One that takes long answers with `status: "running"`; GET it
// until it's `done` or `failed`.

export const API_PREFIX = "/mcp/api/"

const expect = z.string().optional()
const rev = z.number().int().positive().optional()
const json = z.record(z.string(), z.unknown())
// An ID the app makes for something new, so sending it twice adds it once.
// Always 12 characters, so one never meets another block's ID by chance.
const madeId = z.string().regex(/^[a-z0-9]{12}$/)
const editsBody = z.object({
  title: z.string().min(1).max(200).optional(),
  edits: z
    .array(
      z.discriminatedUnion("op", [
        z.object({
          op: z.literal("replace"),
          block: z.string(),
          text: z.string().optional(),
          value: json.optional(),
          expect,
          rev,
        }),
        z.object({
          op: z.literal("insert"),
          after: z.string().nullable(),
          id: madeId.optional(),
          text: z.string().optional(),
          values: z.array(json).optional(),
        }),
        z.object({ op: z.literal("delete"), block: z.string(), expect, rev }),
        z.object({ op: z.literal("move"), block: z.string(), after: z.string().nullable() }),
      ]),
    )
    .default([]),
  format: z.enum(["simple", "rich"]).optional(),
  force: z.boolean().optional(),
  path: z.string().optional(),
  archived: z.boolean().optional(),
  message: z.string().max(500).optional(),
})
const createBody = z.object({
  path: z.string(),
  title: z.string().min(1).max(200),
  markdown: z.string().default(""),
  format: z.enum(["simple", "rich"]).optional(),
  message: z.string().max(500).optional(),
})
// Marks are checked and tidied as a page's are (src/rich.ts).
const marks = z
  .array(z.looseObject({ from: z.number().int(), to: z.number().int(), type: z.string() }))
  .transform((m) => m as Array<Mark>)
const notes = z
  .object({ text: z.string().max(NOTES_LIMIT), marks: marks.optional() })
  .transform((n) => strip(n) as Text)
const addTodoBody = z.object({
  text: z.string().min(1).max(2000),
  marks: marks.optional(),
  notes: notes.optional(),
  id: madeId.optional(),
  space: z.string().default("personal"),
  page: z.string().optional(),
  topic: z.string().trim().min(1).max(200).optional(),
  parent: z.string().optional(),
  parentExpect: z.string().optional(),
})
const setTodoBody = z.object({
  space: z.string(),
  page: z.string(),
  todo: z.string(),
  expect: z.string(),
  checked: z.boolean().optional(),
  under: z.boolean().optional(),
  text: z.string().min(1).max(2000).optional(),
  marks: marks.optional(),
  level: z.number().int().min(0).max(3).optional(),
  parent: z.string().nullable().optional(),
  parentExpect: z.string().optional(),
  notes: notes.nullable().optional(),
  expectNotes: z.string().optional(),
})
const deleteTodoBody = setTodoBody.pick({
  space: true,
  page: true,
  todo: true,
  expect: true,
  expectNotes: true,
  under: true,
})
const askBody = z.object({
  id: madeId,
  text: z.string().trim().min(1).max(4000),
})
const when = z.string().max(100)
const draft = z.string().max(4000)
const reviewBody = z.discriminatedUnion("action", [
  z.object({ action: z.literal("memory"), revision: z.int().nonnegative(), text: draft }),
  z.object({ action: z.literal("weekly"), enabled: z.boolean() }),
  z.object({
    action: z.enum(["accept", "dismiss"]),
    id: askBody.shape.id,
    revision: z.int().positive(),
    pages: z.array(z.string().max(100)).max(4).optional(),
    weeks: z.int().min(1).max(4).optional(),
  }),
  z.object({
    action: z.literal("propose"),
    id: askBody.shape.id,
    page: z.string().max(100),
    todo: z.string().max(100),
    due: when.min(1),
    draft: draft.default(""),
  }),
  z.object({
    action: z.enum(["save", "cancel", "done"]),
    id: askBody.shape.id,
    revision: z.int().positive(),
    due: when.optional(),
    draft: draft.optional(),
  }),
])
export type Review = z.infer<typeof reviewBody>
const versionBody = z.object({ message: z.string().max(500).optional() })
const uploadBody = z.object({
  filename: z.string().min(1).max(200),
  contentType: z.string().min(1).max(200),
  page: z.string().optional(),
})

export async function handleApi(
  request: Request,
  ops: Operations,
  personal: boolean,
): Promise<Response> {
  const parts = new URL(request.url).pathname
    .slice(API_PREFIX.length)
    .split("/")
    .filter(Boolean)
    .map(decodeURIComponent)
  const [first, space = "", kind] = parts
  const key =
    parts.length === 1 &&
    (first === "me" || first === "spaces" || first === "todos" || first === "search")
      ? first
      : first === "todos" && space === "delete" && parts.length === 2
        ? "delete-todo"
        : first === "spaces" && kind === "pages"
          ? parts.length === 3
            ? "pages"
            : "page"
          : first === "spaces" && kind === "versions" && parts.length === 3
            ? "versions"
            : first === "spaces" && kind === "attachments" && parts.length <= 4
              ? parts.length === 3
                ? "attachments"
                : "attachment"
              : "none"
  // A page path's slashes may arrive encoded or not.
  const page = parts.slice(3).join("/")
  const body = async <T>(schema: z.ZodType<T>) => {
    const parsed = schema.safeParse(await request.json().catch(() => undefined))
    if (!parsed.success) throw new BadInput(`Invalid body: ${z.prettifyError(parsed.error)}`)
    return parsed.data
  }
  let legacyPageAdd = false
  try {
    if (first === "assistant" && parts.length <= 3) {
      if (!personal)
        return error(
          403,
          "Update to Guillam 0.9 or later, then sign out and sign in again for Chat. Your notes still sync.",
        )
      const ns = env.ASSISTANT as unknown as DurableObjectNamespace<Assistant>
      const assistant = ns.getByName(ops.user.userId)
      const [, id, action] = parts
      const post = request.method === "POST"
      if (!id && request.method === "GET") return Response.json(await assistant.personal(ops.user))
      if (post && id === "review" && !action) {
        return Response.json(await assistant.personal(ops.user, await body(reviewBody)))
      }
      if (post && !id) {
        const { id, text } = await body(askBody)
        return Response.json(await assistant.ask(ops.user, id, text))
      }
      if (!id || (action ? !post || action !== "undo" : request.method !== "GET")) {
        return error(404, "No such endpoint.")
      }
      const turn = await (action ? assistant.undo(id) : assistant.result(id))
      return turn ? Response.json(turn) : error(404, "No such request.")
    }
    switch (`${request.method} ${key}`) {
      case "GET me":
        return Response.json(ops.user)
      case "GET spaces":
        return Response.json(await ops.listSpaces())
      case "GET todos": {
        const done = new URL(request.url).searchParams.get("done") === "1"
        return Response.json(await ops.listTodos(undefined, done))
      }
      case "POST todos": {
        const { space, ...todo } = await body(addTodoBody)
        // Build 8 has no personal grant. Its queued adds name the Space by ID.
        legacyPageAdd = !personal && space !== "personal" && !!todo.id && !!todo.page
        const result = await ops.addTodo(space, strip(todo))
        return Response.json(result, { status: result.added ? 201 : 200 })
      }
      case "PATCH todos": {
        const { space, page, todo, expect, ...change } = await body(setTodoBody)
        return Response.json(await ops.setTodo(space, page, todo, expect, strip(change)))
      }
      case "POST delete-todo": {
        const { space, page, todo, expect, under, expectNotes } = await body(deleteTodoBody)
        return Response.json(await ops.deleteTodo(space, page, todo, expect, under, expectNotes))
      }
      case "GET search": {
        const params = new URL(request.url).searchParams
        return Response.json(
          await ops.search(params.get("q") ?? "", params.get("space") || undefined),
        )
      }
      case "GET pages": {
        const archived = new URL(request.url).searchParams.get("archived") === "1"
        return Response.json(await ops.listPages(space, archived))
      }
      case "POST pages": {
        const created = await ops.createPage(space, strip(await body(createBody)))
        return Response.json(await ops.readPage(space, created.page.id), { status: 201 })
      }
      case "GET page":
        return Response.json(await ops.readPage(space, page))
      case "PATCH page": {
        const { path, archived, ...change } = await body(editsBody)
        let id = page
        if (path !== undefined) id = (await ops.movePage(space, page, path, change.message)).page.id
        if (
          (path === undefined && archived === undefined) ||
          change.edits.length > 0 ||
          change.title !== undefined ||
          change.format !== undefined
        ) {
          id = (await ops.updatePage(space, id, strip(change))).page.id
        }
        if (archived !== undefined) await ops.archivePage(space, id, archived, change.message)
        return Response.json(await ops.readPage(space, id))
      }
      case "POST versions":
        return Response.json(await ops.saveVersion(space, (await body(versionBody)).message))
      case "POST attachments":
        return Response.json(await ops.createUpload(space, strip(await body(uploadBody))), {
          status: 201,
        })
      case "GET attachment": {
        const { bytes: _bytes, ...att } = await ops.getAttachment(space, page, 0)
        return Response.json(att)
      }
    }
    return error(404, "No such endpoint.")
  } catch (e) {
    const message = e instanceof Error ? e.message : String(e)
    // A 400/403/404 makes the old phone resend the words to Personal. A
    // destination conflict keeps them on the phone even after losing access.
    if (
      legacyPageAdd &&
      (e instanceof Missing ||
        e instanceof Forbidden ||
        /^(No page |The page ".*" is archived)/.test(message))
    )
      return error(409, message)
    if (e instanceof Missing) return error(404, message)
    if (e instanceof Forbidden) return error(403, message)
    if (e instanceof BadInput) return error(400, message)
    // A Space's Durable Object throws its errors across RPC, which keeps
    // only the message.
    if (message.startsWith(CONFLICT)) return error(409, message)
    if (message.startsWith("Invalid follow-up:")) return error(400, message)
    if (/^No (page|block|attachment) /.test(message)) return error(404, message)
    if (
      /^(A page already exists|A page can't move inside itself|The page "[^"]*" is archived|Invalid page path|Converting to simple loses|This page is simple|This to-do is in a list|To-dos nest|A to-do can't|A replace needs|A block needs)/.test(
        message,
      )
    )
      return error(400, message)
    console.error(JSON.stringify({ event: "api_error", error: message }))
    return error(500, message)
  }
}

const error = (status: number, message: string) => Response.json({ error: message }, { status })
