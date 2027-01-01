import { McpServer, ResourceTemplate } from "@modelcontextprotocol/server"
import { z } from "zod"
import { INLINE_LIMIT, NOTES_LIMIT, type Operations } from "./ops"
import { notesFromMarkdown, notesMarkdown } from "./rich"

// The MCP server for one request: tools and resources over the caller's
// operations (src/ops.ts). It holds no logic of its own.

const space = z
  .string()
  .describe('Space ID from list_spaces, such as "sp_k2j4h5g6f7", or "personal" for your own Space.')
const page = z.string().describe('Page ID ("pg_…") or path ("projects/notes-app").')
const message = z
  .string()
  .max(500)
  .optional()
  .describe("Optional note for the version history, such as why you made the change.")

const expect = z
  .string()
  .optional()
  .describe(
    "The block's text as you last read it. If the block has changed since, the edit is refused rather than overwriting someone else's change.",
  )
const rev = z
  .number()
  .int()
  .positive()
  .optional()
  .describe("Rich pages: the block's rev you read; the edit is refused if it has changed since.")
const richBlock = z
  .record(z.string(), z.unknown())
  .describe(
    'Rich pages: a block as JSON, such as {"type":"paragraph","text":"Hi","marks":[{"from":0,"to":2,"type":"underline"}]}.',
  )
const blockEdit = z.discriminatedUnion("op", [
  z.object({
    op: z.literal("replace"),
    block: z.string(),
    text: z.string().optional().describe("The block's new Markdown."),
    value: richBlock.optional(),
    expect,
    rev,
  }),
  z.object({
    op: z.literal("insert"),
    after: z.string().nullable().describe("Block ID to insert after; null inserts at the top."),
    text: z.string().optional(),
    values: z.array(richBlock).optional(),
  }),
  z.object({ op: z.literal("delete"), block: z.string(), expect, rev }),
  z.object({ op: z.literal("move"), block: z.string(), after: z.string().nullable() }),
])

const notes = z.string().max(NOTES_LIMIT)

const json = (value: unknown) => ({
  content: [{ type: "text" as const, text: JSON.stringify(value, null, 2) }],
})

// Runs a tool and turns a thrown error into a tool error the model can read.
const run = async (fn: () => Promise<unknown>) => {
  try {
    return json(await fn())
  } catch (error) {
    const text = error instanceof Error ? error.message : String(error)
    console.error(JSON.stringify({ event: "tool_error", error: text }))
    return { content: [{ type: "text" as const, text }], isError: true }
  }
}

const readOnly = { readOnlyHint: true, destructiveHint: false, openWorldHint: false }
const writes = { readOnlyHint: false, destructiveHint: false, openWorldHint: false }

export function notesServer(ops: Operations) {
  const server = new McpServer(
    { name: "notes", version: "0.1.0" },
    {
      instructions: `Notes in Spaces: a personal Space for each user, and shared Team Spaces.
Pages are simple (Markdown) or rich (blocks as JSON, with Markdown derived). read_page returns
each block with an ID, and on rich pages a rev; update_page can change single blocks by ID, which
is safer than rewriting a long page. On a rich page, a block replaced with Markdown loses what
Markdown can't say (underline, colour); give the block as JSON in value to keep it. Edits are saved at once and
committed to the Space's git history in batches; call save_version to commit now with a message.
To-dos are Markdown task items (- [ ] / - [x]), or {"type":"todo","checked":true,...} on rich
pages. list_todos gathers them from every page; add_todo files a new one. They nest four deep (a
rich block's level, 0 to 3), and can have notes: paragraphs indented under the item, or
"notes":{"text","marks"} on a rich block. A block edit that doesn't mention a to-do's notes keeps
them. Web addresses in to-dos and notes show as links. Link to another page with [text](notes:<pageId>), or a "page" mark on rich pages.
Tables are GFM tables, or {"type":"table","rows":[[{"text":"Head"}],[{"text":"Cell"}]]} on rich
pages (the first row is the header). Reorder blocks with a move edit, {"op":"move","block","after"}.
Attachments are referenced from pages as ![caption](att:<attachmentId>).`,
    },
  )

  // ── Spaces ──

  server.registerTool(
    "list_spaces",
    { description: "List the Spaces you can use, with your role in each.", annotations: readOnly },
    () => run(() => ops.listSpaces()),
  )

  server.registerTool(
    "create_team_space",
    {
      description: "Create a Team Space. You become its owner and can add members.",
      inputSchema: z.object({ name: z.string().min(1).max(100) }),
      annotations: writes,
    },
    ({ name }) => run(() => ops.createTeamSpace(name)),
  )

  server.registerTool(
    "list_members",
    {
      description: "List a Space's members and roles.",
      inputSchema: z.object({ space }),
      annotations: readOnly,
    },
    ({ space }) => run(() => ops.listMembers(space)),
  )

  server.registerTool(
    "add_member",
    {
      description:
        "Add someone to a Team Space by email, or change their role. Owners only. They see the Space when they next sign in.",
      inputSchema: z.object({
        space,
        email: z.string(),
        role: z.enum(["owner", "editor", "viewer"]).default("editor"),
      }),
      annotations: writes,
    },
    ({ space, email, role }) => run(() => ops.addMember(space, email, role)),
  )

  server.registerTool(
    "remove_member",
    {
      description: "Remove someone from a Team Space. Owners only.",
      inputSchema: z.object({ space, email: z.string() }),
      annotations: { ...writes, destructiveHint: true },
    },
    ({ space, email }) => run(() => ops.removeMember(space, email)),
  )

  // ── Pages ──

  server.registerTool(
    "list_pages",
    {
      description:
        'List a Space\'s pages, sorted by path. Paths form the tree: "projects/notes-app" is under "projects".',
      inputSchema: z.object({ space, include_archived: z.boolean().default(false) }),
      annotations: readOnly,
    },
    ({ space, include_archived }) => run(() => ops.listPages(space, include_archived)),
  )

  server.registerTool(
    "read_page",
    {
      description: "Read a page: its title, tags, Markdown, and its blocks with their IDs.",
      inputSchema: z.object({ space, page }),
      annotations: readOnly,
    },
    ({ space, page }) =>
      run(async () => {
        const { source: _source, todos: _todos, ...rest } = await ops.readPage(space, page)
        return rest
      }),
  )

  server.registerTool(
    "create_page",
    {
      description:
        "Create a page. The path is lowercase slugs joined by '/', such as 'projects/notes-app'. Write the body as Markdown without a title heading; the title is separate.",
      inputSchema: z.object({
        space,
        path: z.string(),
        title: z.string().min(1).max(200),
        markdown: z.string().default(""),
        tags: z.array(z.string()).optional(),
        format: z
          .enum(["simple", "rich"])
          .optional()
          .describe(
            "simple (the default) stores Markdown; rich stores blocks as JSON, with Markdown derived.",
          ),
        message,
      }),
      annotations: writes,
    },
    ({ space, ...input }) => run(() => ops.createPage(space, strip(input))),
  )

  server.registerTool(
    "update_page",
    {
      description:
        "Change a page. Either replace the whole body with `markdown`, or change blocks by ID with `edits` (replace, insert, delete, move), using IDs from read_page. Title and tags can change with either.",
      inputSchema: z.object({
        space,
        page,
        title: z.string().min(1).max(200).optional(),
        tags: z.array(z.string()).optional(),
        markdown: z.string().optional(),
        edits: z.array(blockEdit).optional(),
        format: z
          .enum(["simple", "rich"])
          .optional()
          .describe(
            "Convert the page first. Rich to simple refuses to drop formatting unless force.",
          ),
        force: z.boolean().optional(),
        message,
      }),
      annotations: writes,
    },
    ({ space, page, ...input }) => run(() => ops.updatePage(space, page, strip(input))),
  )

  server.registerTool(
    "move_page",
    {
      description: "Move or rename a page, with the pages under it, to a new path.",
      inputSchema: z.object({ space, page, to: z.string(), message }),
      annotations: writes,
    },
    ({ space, page, to, message }) => run(() => ops.movePage(space, page, to, message)),
  )

  server.registerTool(
    "archive_page",
    {
      description:
        "Archive a page with the pages under it (hiding them from list_pages, search and to-dos), or unarchive it with archived: false, which brings back the pages archived with it. Either goes to a free path if its own is taken. History is kept.",
      inputSchema: z.object({ space, page, archived: z.boolean().default(true), message }),
      annotations: writes,
    },
    ({ space, page, archived, message }) =>
      run(() => ops.archivePage(space, page, archived, message)),
  )

  // ── To-dos ──

  server.registerTool(
    "list_todos",
    {
      description:
        "List to-dos from the pages of one Space or every Space you can use, grouped by Space and page. Open ones only, with the finished ones they're under, unless include_done. Each has its level, the parent it's under and its notes as Markdown, if any.",
      inputSchema: z.object({ space: space.optional(), include_done: z.boolean().default(false) }),
      annotations: readOnly,
    },
    ({ space, include_done }) =>
      run(async () =>
        (await ops.listTodos(space, include_done)).map((group) => ({
          ...group,
          pages: group.pages.map((p) => ({
            ...p,
            todos: p.todos.map(({ notes, ...t }) => ({
              ...t,
              ...(notes ? { notes: notesMarkdown(notes) } : {}),
            })),
          })),
        })),
      ),
  )

  server.registerTool(
    "add_todo",
    {
      description:
        "Add a to-do to a page. Name the page, or a topic; without either it goes to the Space's To-dos page. Use update_page to add one with formatting or at a certain place.",
      inputSchema: z.object({
        space: space.default("personal"),
        text: z.string().min(1).max(2000).describe("The to-do as plain text, on one line."),
        page: page.optional(),
        topic: z
          .string()
          .trim()
          .min(1)
          .max(200)
          .optional()
          .describe("A top-level page's title. The page is created if there isn't one."),
        parent: z
          .string()
          .optional()
          .describe("The id of a to-do to put it under, from list_todos. Name its page too."),
        parent_expect: z
          .string()
          .optional()
          .describe("The parent's text from list_todos. If it has changed since, this is refused."),
        notes: notes.optional().describe("Details to keep with it, in Markdown, links included."),
      }),
      annotations: writes,
    },
    ({ space, notes, parent_expect, ...input }) =>
      run(() =>
        ops.addTodo(
          space,
          strip({
            ...input,
            parentExpect: parent_expect,
            notes: notes === undefined ? undefined : notesFromMarkdown(notes),
          }),
        ),
      ),
  )

  server.registerTool(
    "set_todo",
    {
      description:
        "Change a to-do from list_todos: tick it, which ticks the to-dos under it too, untick it, set its notes, or put it under another. Without checked, notes or parent, it's ticked.",
      inputSchema: z.object({
        space,
        page,
        todo: z.string().describe("The to-do's id from list_todos."),
        expect: z
          .string()
          .describe("The to-do's text from list_todos. If it has changed since, this is refused."),
        checked: z.boolean().optional(),
        under: z
          .boolean()
          .default(true)
          .describe("Whether ticking it ticks the to-dos under it. Unticking never changes them."),
        notes: notes
          .optional()
          .describe(
            'Its new notes, in Markdown; "" removes them. They replace the notes in expect_notes, and go below any others.',
          ),
        expect_notes: z.string().optional().describe("Its notes as list_todos gave them."),
        parent: z
          .string()
          .nullable()
          .optional()
          .describe("The id of a to-do on the page to put it under, or null for none."),
        parent_expect: z.string().optional().describe("The parent's text from list_todos."),
      }),
      annotations: writes,
    },
    ({ space, page, todo, expect, notes, expect_notes, parent_expect, ...change }) =>
      run(() => {
        const ticks = notes === undefined && change.parent === undefined
        return ops.setTodo(
          space,
          page,
          todo,
          expect,
          strip({
            ...change,
            checked: change.checked ?? (ticks ? true : undefined),
            parentExpect: parent_expect,
            notes: notes === undefined ? undefined : notes.trim() ? notesFromMarkdown(notes) : null,
            expectNotes:
              expect_notes === undefined ? undefined : notesFromMarkdown(expect_notes).text,
          }),
        )
      }),
  )

  server.registerTool(
    "search",
    {
      description:
        "Full-text search of page titles and text, in one Space or every Space you can use.",
      inputSchema: z.object({
        query: z.string().min(1),
        space: space.optional(),
        limit: z.number().int().min(1).max(50).default(20),
      }),
      annotations: readOnly,
    },
    ({ query, space, limit }) => run(() => ops.search(query, space, limit)),
  )

  // ── History ──

  server.registerTool(
    "page_history",
    {
      description:
        "A page's commits in its Space's git history, newest first, plus who has edits not committed yet.",
      inputSchema: z.object({ space, page, limit: z.number().int().min(1).max(100).default(20) }),
      annotations: readOnly,
    },
    ({ space, page, limit }) => run(() => ops.pageHistory(space, page, limit)),
  )

  server.registerTool(
    "restore_page",
    {
      description:
        "Set a page's title, tags and text back to how they were at a commit from page_history.",
      inputSchema: z.object({
        space,
        page,
        commit: z.string().describe("Full commit hash."),
        message,
      }),
      annotations: writes,
    },
    ({ space, page, commit, message }) => run(() => ops.restorePage(space, page, commit, message)),
  )

  server.registerTool(
    "save_version",
    {
      description: "Commit your edits in a Space to its history now, with an optional message.",
      inputSchema: z.object({ space, message }),
      annotations: writes,
    },
    ({ space, message }) => run(() => ops.saveVersion(space, message)),
  )

  // ── Attachments ──

  server.registerTool(
    "attach_file",
    {
      description: `Store a file (base64, up to ${INLINE_LIMIT / 1024 / 1024} MB) in a Space, optionally linked to a page. Returns Markdown to put in a page.`,
      inputSchema: z.object({
        space,
        filename: z.string().min(1),
        content_type: z.string().default("application/octet-stream"),
        base64: z.string(),
        page: page.optional(),
      }),
      annotations: writes,
    },
    ({ space, filename, content_type, base64, page }) =>
      run(() =>
        ops.attachFile(space, strip({ filename, contentType: content_type, base64, page })),
      ),
  )

  server.registerTool(
    "create_upload",
    {
      description:
        "Get a URL to PUT a large file to (up to 100 MB, valid 15 minutes), for files you can't send inline.",
      inputSchema: z.object({
        space,
        filename: z.string().min(1),
        content_type: z.string().default("application/octet-stream"),
        page: page.optional(),
      }),
      annotations: writes,
    },
    ({ space, filename, content_type, page }) =>
      run(() => ops.createUpload(space, strip({ filename, contentType: content_type, page }))),
  )

  server.registerTool(
    "list_attachments",
    {
      description: "List a Space's attachments, or one page's.",
      inputSchema: z.object({ space, page: page.optional() }),
      annotations: readOnly,
    },
    ({ space, page }) => run(() => ops.listAttachments(space, page)),
  )

  server.registerTool(
    "get_attachment",
    {
      description:
        "An attachment's details and a download URL valid for 15 minutes. Images under 1 MB come back as images, text files under 256 KB as text.",
      inputSchema: z.object({ space, id: z.string() }),
      annotations: readOnly,
    },
    async ({ space, id }) => {
      try {
        const { bytes, ...att } = await ops.getAttachment(space, id, 1024 * 1024)
        const content: Array<
          { type: "text"; text: string } | { type: "image"; data: string; mimeType: string }
        > = [{ type: "text", text: JSON.stringify(att, null, 2) }]
        if (bytes && att.contentType.startsWith("image/")) {
          content.push({ type: "image", data: base64(bytes), mimeType: att.contentType })
        } else if (
          bytes &&
          bytes.byteLength <= 256 * 1024 &&
          /^text\/|json|xml|markdown/.test(att.contentType)
        ) {
          content.push({ type: "text", text: new TextDecoder().decode(bytes) })
        }
        return { content }
      } catch (error) {
        return {
          content: [{ type: "text" as const, text: String((error as Error).message ?? error) }],
          isError: true,
        }
      }
    },
  )

  // ── Resources: pages as notes://<space>/<page id> ──

  server.registerResource(
    "page",
    new ResourceTemplate("notes://{space}/{page}", {
      list: async () => {
        const resources = []
        for (const s of (await ops.listSpaces()) as Array<{ id: string; name: string }>) {
          for (const p of (await ops.listPages(s.id)).pages) {
            resources.push({
              uri: `notes://${s.id}/${p.id}`,
              name: `${s.name}: ${p.title}`,
              mimeType: "text/markdown",
            })
          }
        }
        return { resources }
      },
    }),
    { description: "A page as Markdown, with its title as a heading.", mimeType: "text/markdown" },
    async (uri, { space, page }) => {
      const p = await ops.readPage(String(space), String(page))
      return {
        contents: [
          { uri: uri.href, mimeType: "text/markdown", text: `# ${p.title}\n\n${p.markdown}\n` },
        ],
      }
    },
  )

  return server
}

// Drops undefined fields, which exactOptionalPropertyTypes keeps out of
// optional properties.
export function strip<T extends Record<string, unknown>>(value: T) {
  return Object.fromEntries(Object.entries(value).filter(([, v]) => v !== undefined)) as {
    [K in keyof T]: Exclude<T[K], undefined>
  }
}

const base64 = (bytes: Uint8Array) => {
  let s = ""
  for (let i = 0; i < bytes.length; i += 0x8000)
    s += String.fromCharCode(...bytes.subarray(i, i + 0x8000))
  return btoa(s)
}
