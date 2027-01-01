import { DurableObject, env } from "cloudflare:workers"
import type { CommitPolicy } from "./env"
import {
  assignIds,
  newBlockId,
  type Block,
  newPageId,
  type Page,
  pageMarkdown,
  parsePage,
  SLUG,
  slugOf,
  splitBlocks,
  writePage,
} from "./format"
import { SpaceRepo } from "./git"
import {
  blocksFromMarkdown,
  fitLevels,
  losses,
  type Mark,
  normalizeBlock,
  readRich,
  type RichBlock,
  type RichPage,
  richMarkdown,
  type Text,
  toRich,
  toSimple,
  writeRich,
} from "./rich"
import {
  addTodo,
  checkTodo,
  levelTodo,
  moveTodo,
  type NewTodo,
  noteTodo,
  openTodos,
  removeTodo,
  rewordTodo,
  type Todo,
  todosOf,
  todosUnder,
} from "./todos"

// One Space: the single writer for its pages. Edits apply to the pages
// table at once, so readers see them immediately, and are committed to the
// Space's Artifacts repo in batches, one author per commit (README,
// "Commit batching").

export type SpaceRef = { id: string; repo: string }
export type Actor = { userId: string; name: string; email: string }

// `expect`, when given, is the block's text the edit was based on: if the
// block has changed since, the edit is refused (CONFLICT) instead of
// overwriting someone else's change.
// On rich pages, `rev` does the same by the block's revision, `text` is
// Markdown that converts to blocks, and `value`/`values` give blocks as JSON.
// An insert's `id` is the first new block's, made by the sender: inserting the
// same one again adds nothing.
type Json = Record<string, unknown>
export type BlockEdit =
  | {
      op: "replace"
      block: string
      text?: string | undefined
      value?: Json | undefined
      expect?: string | undefined
      rev?: number | undefined
    }
  | {
      op: "insert"
      after: string | null
      id?: string | undefined
      text?: string | undefined
      values?: Array<Json> | undefined
    }
  | { op: "delete"; block: string; expect?: string | undefined; rev?: number | undefined }
  | { op: "move"; block: string; after: string | null }

// What to change about a to-do; the rest stays.
export type TodoChange = {
  checked?: boolean
  // Ticking it ticks the open to-dos under it too.
  under?: boolean
  text?: string
  // The formatting of its words, which otherwise stays on those that stay.
  marks?: Array<Mark>
  level?: number
  // The to-do on the page to put it under, or null for none.
  parent?: string | null
  parentExpect?: string
  notes?: Text | null
  // The notes' text as the caller read it. When they say something else by
  // now, both are kept.
  expectNotes?: string
}

type AnyPage = Page | RichPage
const isRich = (page: AnyPage): page is RichPage => (page as RichPage).format === "rich"

// Starts the message of an edit refused because its block changed. It's the
// message, not the class, that survives a Durable Object RPC.
export const CONFLICT = "Conflict:"

export type PageSummary = {
  id: string
  path: string
  title: string
  archived: boolean
  updatedAt: string
  updatedBy: string
}

// Where a to-do added without a page or topic goes.
const INBOX = { path: "to-dos", title: "To-dos" }

export class NotFound extends Error {}
export class Invalid extends Error {}

type PageRow = {
  id: string
  path: string
  file: string
  title: string
  source: string
  archived: number
  created_at: string
  updated_at: string
  updated_by: string
}

const fileFor = (path: string, archived: boolean, rich = false) =>
  `${archived ? "archive" : "pages"}/${path}.${rich ? "json" : "md"}`

// The files a page's row stands for: a rich page's .json and its derived .md.
const filesOf = (file: string) =>
  file.endsWith(".json") ? [file, file.replace(/\.json$/, ".md")] : [file]

const load = (row: { file: string; source: string }): AnyPage =>
  row.file.endsWith(".json") ? readRich(row.source) : parsePage(row.source)

const markdownOf = (page: AnyPage) => (isRich(page) ? richMarkdown(page) : pageMarkdown(page))

const checkPath = (path: string) => {
  const parts = path.split("/")
  if (
    parts.length === 0 ||
    parts.length > 8 ||
    !parts.every((p) => SLUG.test(p) && p.length <= 64)
  ) {
    throw new Invalid(
      `Invalid page path "${path}": use lowercase slugs joined by "/", such as "projects/notes-app".`,
    )
  }
}

const utf8 = (s: string) => new TextEncoder().encode(s).byteLength

// How much an edit changed, by block: blocks added, changed or removed, and
// the bytes of their text.
const blockText = (b: { id: string } & Json) =>
  typeof b.text === "string" && Object.keys(b).length === 2 ? b.text : JSON.stringify(b)
const measure = (before: AnyPage | null, after: AnyPage | null) => {
  const old = new Map((before?.blocks ?? []).map((b) => [b.id, blockText(b as never)]))
  const now = new Map((after?.blocks ?? []).map((b) => [b.id, blockText(b as never)]))
  let blocks = 0
  let bytes = 0
  for (const [id, text] of now) {
    if (old.get(id) !== text) {
      blocks++
      bytes += utf8(text)
    }
  }
  for (const [id, text] of old) {
    if (!now.has(id)) {
      blocks++
      bytes += utf8(text)
    }
  }
  if (before?.title !== after?.title) bytes += utf8(after?.title ?? before?.title ?? "")
  return { blocks, bytes }
}

const now = () => new Date().toISOString()

export class Space extends DurableObject<Env> {
  private sql = this.ctx.storage.sql
  private repo: SpaceRepo | null = null
  private ref: SpaceRef | null = null

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env)
    ctx.blockConcurrencyWhile(async () => {
      this.sql.exec(`
        CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS pages (
          id TEXT PRIMARY KEY,
          path TEXT NOT NULL,
          file TEXT NOT NULL UNIQUE,
          title TEXT NOT NULL,
          source TEXT NOT NULL,
          archived INTEGER NOT NULL DEFAULT 0,
          created_at TEXT NOT NULL,
          updated_at TEXT NOT NULL,
          updated_by TEXT NOT NULL
        );
        CREATE VIRTUAL TABLE IF NOT EXISTS pages_fts USING fts5(page_id UNINDEXED, title, body);
        -- The pages archived with a topic, so restoring it brings back those
        -- and not pages archived under it before. \`path\` is the topic's own
        -- path before archiving, kept on its row.
        CREATE TABLE IF NOT EXISTS archived_with (
          page_id TEXT PRIMARY KEY,
          topic TEXT NOT NULL,
          path TEXT
        );
        CREATE TABLE IF NOT EXISTS pending (
          author_id TEXT PRIMARY KEY,
          name TEXT NOT NULL,
          email TEXT NOT NULL,
          first_at INTEGER NOT NULL,
          last_at INTEGER NOT NULL,
          bytes INTEGER NOT NULL,
          blocks INTEGER NOT NULL,
          messages TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS pending_files (
          author_id TEXT NOT NULL,
          file TEXT NOT NULL,
          PRIMARY KEY (author_id, file)
        );
        CREATE TABLE IF NOT EXISTS versions (
          id INTEGER PRIMARY KEY AUTOINCREMENT,
          author_id TEXT NOT NULL,
          name TEXT NOT NULL,
          email TEXT NOT NULL,
          trigger TEXT NOT NULL,
          message TEXT NOT NULL,
          bytes INTEGER NOT NULL,
          blocks INTEGER NOT NULL,
          last_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS version_files (
          version_id INTEGER NOT NULL,
          file TEXT NOT NULL,
          content TEXT,
          PRIMARY KEY (version_id, file)
        );
        CREATE TABLE IF NOT EXISTS commits (
          oid TEXT,
          author TEXT NOT NULL,
          trigger TEXT NOT NULL,
          files INTEGER NOT NULL,
          bytes INTEGER NOT NULL,
          blocks INTEGER NOT NULL,
          at TEXT NOT NULL,
          error TEXT
        );
        CREATE TABLE IF NOT EXISTS attachments (
          id TEXT PRIMARY KEY,
          key TEXT NOT NULL,
          filename TEXT NOT NULL,
          content_type TEXT NOT NULL,
          size INTEGER NOT NULL,
          page_id TEXT,
          created_by TEXT NOT NULL,
          created_at TEXT NOT NULL
        );
      `)
      const rows = this.sql
        .exec<{ key: string; value: string }>("SELECT key, value FROM meta")
        .toArray()
      const meta = Object.fromEntries(rows.map((r) => [r.key, r.value]))
      if (meta.id && meta.repo) this.ref = { id: meta.id, repo: meta.repo }
    })
  }

  private get policy(): CommitPolicy {
    return env.COMMIT_POLICY as CommitPolicy
  }

  private git() {
    if (!this.ref) throw new Error("Space is not set up")
    const name = this.ref.repo
    this.repo ??= new SpaceRepo(() => env.ARTIFACTS.get(name))
    return this.repo
  }

  // Binds this object to its Space and, the first time, loads any pages
  // already in the repo. Every call from the Worker passes the ref.
  async setup(ref: SpaceRef) {
    if (this.ref) {
      if (this.ref.id !== ref.id || this.ref.repo !== ref.repo)
        throw new Error("Space ref mismatch")
      return
    }
    this.ref = ref
    const files = await this.git().files("")
    for (const [file, source] of files) {
      const archived = file.startsWith("archive/")
      if (!archived && !file.startsWith("pages/")) continue
      // A rich page's .md is derived from its .json.
      if (file.endsWith(".md") && files.has(file.replace(/\.md$/, ".json"))) continue
      if (!file.endsWith(".md") && !file.endsWith(".json")) continue
      let page: AnyPage
      try {
        page = load({ file, source })
      } catch {
        continue
      }
      const path = file.replace(/^(pages|archive)\//, "").replace(/\.(md|json)$/, "")
      this.putPage(page, path, archived, { userId: "import", name: "import", email: "" })
    }
    this.sql.exec(
      "INSERT OR REPLACE INTO meta (key, value) VALUES ('id', ?), ('repo', ?)",
      ref.id,
      ref.repo,
    )
  }

  // ── Reads ──

  listPages(includeArchived: boolean): Array<PageSummary> {
    return this.sql
      .exec<PageRow>(
        `SELECT * FROM pages ${includeArchived ? "" : "WHERE archived = 0"} ORDER BY archived, path`,
      )
      .toArray()
      .map((row) => ({
        id: row.id,
        path: row.path,
        title: row.title,
        archived: row.archived === 1,
        updatedAt: row.updated_at,
        updatedBy: row.updated_by,
      }))
  }

  private row(ref: string): PageRow {
    const row = this.sql
      .exec<PageRow>("SELECT * FROM pages WHERE id = ? OR path = ?", ref, ref)
      .toArray()
      .sort((a, b) => a.archived - b.archived)[0]
    if (!row) throw new NotFound(`No page "${ref}" in this Space.`)
    return row
  }

  readPage(ref: string) {
    const row = this.row(ref)
    const page = load(row)
    return {
      id: row.id,
      path: row.path,
      title: row.title,
      format: isRich(page) ? ("rich" as const) : ("simple" as const),
      tags: page.tags,
      archived: row.archived === 1,
      updatedAt: row.updated_at,
      updatedBy: row.updated_by,
      blocks: page.blocks as Array<Block | RichBlock>,
      todos: listed(page),
      markdown: markdownOf(page),
      source: row.source,
    }
  }

  search(query: string, limit: number) {
    // Each word is matched as a prefix, so user input can't break FTS syntax.
    const terms = query
      .split(/\s+/)
      .map((t) => t.replace(/"/g, ""))
      .filter(Boolean)
      .map((t) => `"${t}"*`)
    if (terms.length === 0) return []
    return this.sql
      .exec<{ id: string; path: string; title: string; snippet: string }>(
        `SELECT p.id, p.path, p.title, snippet(pages_fts, 2, '**', '**', '…', 16) AS snippet
         FROM pages_fts JOIN pages p ON p.id = pages_fts.page_id
         WHERE pages_fts MATCH ? AND p.archived = 0
         ORDER BY rank LIMIT ?`,
        terms.join(" "),
        limit,
      )
      .toArray()
  }

  // The pages with to-dos, in page tree order.
  listTodos(includeDone: boolean) {
    return this.sql
      .exec<PageRow>("SELECT * FROM pages WHERE archived = 0 ORDER BY path")
      .toArray()
      .map((row) => {
        const todos = listed(load(row))
        const { id, path, title } = row
        return { id, path, title, todos: includeDone ? todos : openTodos(todos) }
      })
      .filter((page) => page.todos.length > 0)
  }

  async history(ref: string, limit: number) {
    const row = this.row(ref)
    // A version being pushed shows as a commit, or as pending if that fails.
    await this.committing
    const commits = await this.git().history(row.file, limit)
    const pending = this.sql
      .exec<{ name: string; email: string; last_at: number }>(
        `SELECT p.name, p.email, p.last_at FROM pending p
         JOIN pending_files f ON f.author_id = p.author_id WHERE f.file = ?
         UNION ALL
         SELECT v.name, v.email, v.last_at FROM versions v
         JOIN version_files f ON f.version_id = v.id WHERE f.file = ?`,
        row.file,
        row.file,
      )
      .toArray()
      .map((p) => ({ author: p.name, email: p.email, lastEdit: new Date(p.last_at).toISOString() }))
    return {
      page: { id: row.id, path: row.path, file: row.file },
      pendingChanges: pending,
      commits: commits.map((c) => ({
        commit: c.oid,
        message: c.message,
        author: c.author.name,
        email: c.author.email,
        at: new Date(c.timestamp * 1000).toISOString(),
      })),
    }
  }

  // ── Writes ──

  createPage(
    actor: Actor,
    input: {
      path: string
      title: string
      markdown: string
      tags: Array<string>
      format?: "simple" | "rich"
      message?: string
    },
  ) {
    checkPath(input.path)
    const rich = input.format === "rich"
    const files = filesOf(fileFor(input.path, false, rich))
    return this.edit(actor, files, input.message ?? `Create ${input.path}`, () => {
      const taken = this.sql
        .exec("SELECT 1 FROM pages WHERE archived = 0 AND path = ?", input.path)
        .toArray()
      if (taken.length > 0) throw new Invalid(`A page already exists at "${input.path}".`)
      const simple: Page = {
        id: newPageId(),
        title: input.title,
        tags: input.tags,
        extra: {},
        blocks: assignIds(splitBlocks(input.markdown).map((text) => ({ id: null, text }))),
      }
      const page = rich ? toRich(simple) : simple
      this.putPage(page, input.path, false, actor)
      return { pageId: page.id, ...measure(null, page) }
    })
  }

  // Changes a page's title, tags or blocks. `markdown` replaces every block;
  // `edits` change single blocks by ID; `blocks` (for restores) sets them as is.
  updatePage(
    actor: Actor,
    ref: string,
    input: {
      title?: string
      tags?: Array<string>
      markdown?: string
      edits?: Array<BlockEdit>
      blocks?: Array<Block> | Array<RichBlock>
      message?: string
    },
  ) {
    const { file } = this.row(ref)
    return this.edit(actor, filesOf(file), input.message, () => {
      const row = this.row(ref)
      const before = load(row)
      const page: AnyPage = structuredClone(before)
      const notes: Array<string> = []
      if (input.title !== undefined) page.title = input.title
      if (input.tags !== undefined) page.tags = input.tags
      if (isRich(page)) {
        if (input.blocks !== undefined) {
          const old = new Map(page.blocks.map((b) => [b.id, b.rev]))
          page.blocks = (input.blocks as Array<RichBlock>).map((b) =>
            normalizeBlock({ ...b, rev: (old.get(b.id) ?? 0) + 1 }),
          )
        }
        if (input.markdown !== undefined)
          page.blocks = blocksFromMarkdown(input.markdown, new Set())
        const silent = new Set<string>()
        for (const edit of input.edits ?? []) applyRichEdit(page, edit, notes, silent)
        if (input.edits?.length) {
          keepNotes(before.blocks as Array<RichBlock>, page, silent)
          fitLevels(page.blocks)
        }
      } else {
        if (input.blocks !== undefined) page.blocks = assignIds(input.blocks as Array<Block>)
        if (input.markdown !== undefined) {
          page.blocks = assignIds(splitBlocks(input.markdown).map((text) => ({ id: null, text })))
        }
        for (const edit of input.edits ?? []) applyEdit(page, edit)
      }
      // A page headed by its title keeps the heading in step when renamed
      // (unless the edits already changed it).
      if (input.title !== undefined && input.title !== before.title) {
        const first = page.blocks[0]
        if (isRich(page)) {
          const b = first as RichBlock | undefined
          if (
            b?.type === "heading" &&
            b.level === 1 &&
            b.text === before.title &&
            !(b as { marks?: Array<unknown> }).marks?.length
          ) {
            b.text = input.title
            b.rev += 1
          }
        } else if (first && (first as Block).text === `# ${before.title}`) {
          ;(first as Block).text = `# ${input.title}`
        }
      }
      this.putPage(page, row.path, row.archived === 1, actor)
      return { pageId: row.id, notes, ...measure(before, page) }
    })
  }

  // Converts a page between the simple and rich formats. Rich to simple
  // refuses when it would lose formatting, unless `force`.
  convertPage(actor: Actor, ref: string, to: "simple" | "rich", force: boolean, message?: string) {
    const row = this.row(ref)
    const rich = to === "rich"
    const files = [
      ...new Set([...filesOf(row.file), ...filesOf(fileFor(row.path, row.archived === 1, rich))]),
    ]
    return this.edit(actor, files, message ?? `Convert ${row.path} to ${to}`, () => {
      const current = this.row(ref)
      const page = load(current)
      if (isRich(page) === rich) return { pageId: current.id, blocks: 0, bytes: 0 }
      if (isRich(page)) {
        const lost = losses(page)
        if (lost.length > 0 && !force) {
          throw new Invalid(
            `Converting to simple loses ${lost.join(", ")}. Convert with force to go ahead.`,
          )
        }
      }
      const next = isRich(page) ? toSimple(page) : toRich(page)
      this.putPage(next, current.path, current.archived === 1, actor)
      return { pageId: current.id, ...measure(page, next) }
    })
  }

  // Moves a page and the pages under it to a new path.
  movePage(actor: Actor, ref: string, to: string, message?: string) {
    checkPath(to)
    const plan = () => {
      const row = this.row(ref)
      // Its subpages move with it, so it can't go under one of them.
      if (to.startsWith(`${row.path}/`)) {
        throw new Invalid(`A page can't move inside itself: "${row.path}" to "${to}".`)
      }
      const rows = this.sql
        .exec<PageRow>(
          "SELECT * FROM pages WHERE archived = ? AND (path = ? OR path LIKE ? || '/%')",
          row.archived,
          row.path,
          row.path,
        )
        .toArray()
      const moves = rows.map((r) => {
        const path = to + r.path.slice(row.path.length)
        checkPath(path)
        return { row: r, path, file: fileFor(path, r.archived === 1, r.file.endsWith(".json")) }
      })
      for (const m of moves) {
        const clash = this.sql
          .exec<{ id: string }>("SELECT id FROM pages WHERE file = ?", m.file)
          .toArray()[0]
        if (clash && !rows.some((r) => r.id === clash.id)) {
          throw new Invalid(`A page already exists at "${m.path}".`)
        }
      }
      return { row, moves }
    }
    const first = plan()
    const files = first.moves.flatMap((m) => [...filesOf(m.row.file), ...filesOf(m.file)])
    return this.edit(actor, files, message ?? `Move ${first.row.path} to ${to}`, () => {
      const { row, moves } = plan()
      // Free every old file first, so pages can move into each other's place.
      for (const m of moves)
        this.sql.exec("UPDATE pages SET file = '~' || id WHERE id = ?", m.row.id)
      for (const m of moves) {
        this.sql.exec(
          "UPDATE pages SET path = ?, file = ?, updated_at = ?, updated_by = ? WHERE id = ?",
          m.path,
          m.file,
          now(),
          actor.name,
          m.row.id,
        )
      }
      return { pageId: row.id, blocks: moves.length, bytes: 0 }
    })
  }

  // Archives a page with the pages under it, or brings it back with the
  // pages archived with it. Either goes to a free path, with "-2" and so on
  // after the page's name, when its own is taken.
  setArchived(actor: Actor, ref: string, archived: boolean, message?: string) {
    const verb = archived ? "Archive" : "Unarchive"
    const plan = () => {
      const row = this.row(ref)
      if ((row.archived === 1) === archived)
        return { row, to: row.path, rows: [] as Array<PageRow> }
      const rows = archived
        ? this.sql
            .exec<PageRow>(
              "SELECT * FROM pages WHERE archived = 0 AND (path = ? OR path LIKE ? || '/%')",
              row.path,
              row.path,
            )
            .toArray()
        : [
            row,
            ...this.sql
              .exec<PageRow>(
                `SELECT p.* FROM pages p JOIN archived_with a ON a.page_id = p.id
                 WHERE a.topic = ? AND p.id != ? AND p.archived = 1 AND p.path LIKE ? || '/%'`,
                row.id,
                row.id,
                row.path,
              )
              .toArray(),
          ]
      const stored = this.sql
        .exec<{ path: string | null }>("SELECT path FROM archived_with WHERE page_id = ?", row.id)
        .toArray()[0]?.path
      const base = (!archived && stored) || row.path
      const free = (root: string) =>
        rows.every((r) => {
          const file = fileFor(
            root + r.path.slice(row.path.length),
            archived,
            r.file.endsWith(".json"),
          )
          const clash = this.sql
            .exec<{ id: string }>("SELECT id FROM pages WHERE file = ?", file)
            .toArray()[0]
          return !clash || rows.some((x) => x.id === clash.id)
        })
      let to = base
      for (let n = 2; !free(to); n++) to = `${base}-${n}`
      checkPath(to)
      return { row, to, rows }
    }
    const first = plan()
    const files = first.rows.flatMap((r) => [
      ...filesOf(r.file),
      ...filesOf(
        fileFor(first.to + r.path.slice(first.row.path.length), archived, r.file.endsWith(".json")),
      ),
    ])
    return this.edit(actor, files, message ?? `${verb} ${first.row.path}`, () => {
      const { row, to, rows } = plan()
      for (const r of rows) this.sql.exec("UPDATE pages SET file = '~' || id WHERE id = ?", r.id)
      for (const r of rows) {
        const path = to + r.path.slice(row.path.length)
        this.sql.exec(
          "UPDATE pages SET archived = ?, path = ?, file = ?, updated_at = ?, updated_by = ? WHERE id = ?",
          archived ? 1 : 0,
          path,
          fileFor(path, archived, r.file.endsWith(".json")),
          now(),
          actor.name,
          r.id,
        )
        if (archived) {
          this.sql.exec(
            "INSERT OR REPLACE INTO archived_with (page_id, topic, path) VALUES (?, ?, ?)",
            r.id,
            row.id,
            r.id === row.id ? row.path : null,
          )
        }
      }
      if (!archived) {
        this.sql.exec("DELETE FROM archived_with WHERE topic = ? OR page_id = ?", row.id, row.id)
      }
      return { pageId: row.id, blocks: rows.length, bytes: 0 }
    })
  }

  // The page a new to-do goes on: the one named, the top-level page titled
  // `topic`, or the inbox. `row` is null when that page is still to be made.
  private todoPage(input: { page?: string; topic?: string }) {
    if (input.page !== undefined) {
      const row = this.row(input.page)
      if (row.archived === 1) throw new Invalid(`The page "${row.path}" is archived.`)
      return { row, path: row.path, title: row.title }
    }
    const top = this.sql
      .exec<PageRow>("SELECT * FROM pages WHERE archived = 0 AND path NOT LIKE '%/%' ORDER BY path")
      .toArray()
    const at = (path: string) => top.find((r) => r.path === path) ?? null
    if (input.topic === undefined) return { row: at(INBOX.path), ...INBOX }
    const title = input.topic.trim()
    const named = top.find((r) => r.title.trim().toLowerCase() === title.toLowerCase())
    if (named) return { row: named, path: named.path, title: named.title }
    const slug = slugOf(title, "topic")
    let path = slug
    for (let n = 2; at(path); n++) path = `${slug}-${n}`
    return { row: null, path, title }
  }

  // Adds a to-do to a page, making the page if it's a new topic or the
  // inbox. `id` is the new block's ID, made by the sender: sending the same
  // one again adds nothing.
  async addTodo(
    actor: Actor,
    input: NewTodo & { id?: string; page?: string; topic?: string; parentExpect?: string },
  ): Promise<{ page: PageSummary; todo: string; added: boolean; newPage: boolean }> {
    const { id, page: _page, topic: _topic, parentExpect, ...words } = input
    // Markdown to-dos aren't nested or given notes here, so the page converts.
    const rich = words.parent !== undefined || words.notes !== undefined
    const sent = () => {
      if (id === undefined) return null
      const row = this.sql
        .exec<PageRow>("SELECT * FROM pages WHERE instr(source, ?) > 0", id)
        .toArray()
        .find((r) => load(r).blocks.some((b) => b.id === id))
      return row ? { page: this.summary(row.id), todo: id, added: false, newPage: false } : null
    }
    const before = sent()
    if (before) return before
    const target = this.todoPage(input)
    const files = [
      ...new Set([
        ...(target.row ? filesOf(target.row.file) : []),
        ...(target.row && !rich ? [] : filesOf(fileFor(target.path, false, true))),
      ]),
    ]
    let todo = ""
    const { page } = await this.edit(actor, files, `Add a to-do to ${target.path}`, () => {
      const { row, path, title } = target
      const old = row ? load(row) : null
      let next: AnyPage = old
        ? structuredClone(old)
        : toRich({ id: newPageId(), title, tags: [], extra: {}, blocks: [] })
      const over = todosOf(next).findIndex((t) => t.id === words.parent)
      if (words.parent !== undefined) sameTodo(next, words.parent, parentExpect)
      if (rich && !isRich(next)) next = toRich(next)
      const parent = todosOf(next)[over]?.id
      todo = addTodo(next, { ...words, ...(parent === undefined ? {} : { parent }) }, id)
      this.putPage(next, path, false, actor)
      return { pageId: next.id, ...measure(old, next) }
    })
    return { page, todo, added: true, newPage: target.row === null }
  }

  // Changes a to-do. `under` in the answer is the to-dos ticked with it. Its
  // ID is new when its page had to become rich to take notes or a level.
  async setTodo(actor: Actor, ref: string, id: string, expect: string, change: TodoChange) {
    const { checked, text, marks, level, parent, notes } = change
    const verb =
      level !== undefined || parent !== undefined || notes !== undefined
        ? "Change"
        : text !== undefined
          ? "Reword"
          : checked
            ? "Tick"
            : "Untick"
    const moves = (todo: Todo) => level !== undefined && level !== todo.level
    const files = (todo: Todo) => parent !== undefined && (parent ?? undefined) !== todo.parent
    const noted = (todo: Todo) => notes !== undefined && !!(notes?.text.trim() || todo.notes)
    let under: Array<string> = []
    let now = false
    const done = await this.changeTodo(
      actor,
      ref,
      id,
      expect,
      verb,
      (page, todo, idNow) => {
        const ticks = checked !== undefined && checked !== todo.checked
        const below = checked && change.under ? todosUnder(todosOf(page), todo.id) : []
        under = below.filter((t) => !t.checked).map((t) => t.id)
        now = checked ?? todo.checked
        for (const t of [...(ticks ? [todo.id] : []), ...under]) checkTodo(page, t, now)
        const words = text ?? todo.text
        const reworded =
          words !== todo.text ||
          (marks !== undefined && JSON.stringify(marks) !== JSON.stringify(todo.marks ?? []))
        if (reworded) rewordTodo(page, todo.id, words, marks)
        let changed = ticks || under.length > 0 || reworded
        if (isRich(page)) {
          if (files(todo)) {
            moveTodo(page, todo.id, parent == null ? null : idNow(parent, change.parentExpect))
            changed = true
          }
          if (moves(todo)) changed = levelTodo(page, todo.id, level!) || changed
          if (noted(todo)) {
            changed = noteTodo(page, todo.id, notes!, change.expectNotes ?? "") || changed
          }
        }
        return changed
      },
      (todo) => moves(todo) || files(todo) || noted(todo),
    )
    return { ...done, checked: now, under }
  }

  // Deletes a to-do and its notes, and with `under` the to-dos under it, which
  // otherwise move up a level.
  async deleteTodo(
    actor: Actor,
    ref: string,
    id: string,
    expect: string,
    under = false,
    expectNotes = "",
  ) {
    let gone: Array<string> = []
    const done = await this.changeTodo(actor, ref, id, expect, "Delete", (page, todo) => {
      const children = under ? todosUnder(todosOf(page), id) : []
      // Older phones saw only the title. Current phones delete children
      // first, so a remaining child with notes hasn't been confirmed either.
      if ((todo.notes?.text ?? "") !== expectNotes || children.some((t) => t.notes))
        throw new Invalid(`${CONFLICT} check the to-do's notes before deleting it.`)
      gone = children.map((t) => t.id)
      // From the end, as deleting one from a block of Markdown renumbers the
      // ones after it.
      for (const t of [id, ...gone].toReversed()) removeTodo(page, t)
      return true
    })
    return { ...done, under: gone }
  }

  // Applies `change` to a page for one of its to-dos, unless it returns false.
  // `expect` is the to-do's text as the caller read it: a Markdown task item is
  // known only by its place in its block, so without it a list that changed
  // could get the wrong item changed. When `needsRich`, a simple page becomes
  // rich first.
  private async changeTodo(
    actor: Actor,
    ref: string,
    id: string,
    expect: string,
    verb: string,
    // `idNow` is another to-do's ID on the page as it is now, checked as `id` was.
    change: (page: AnyPage, todo: Todo, idNow: (id: string, expect?: string) => string) => boolean,
    needsRich: (todo: Todo) => boolean = () => false,
  ): Promise<{ page: PageSummary; todo: string }> {
    const find = () => {
      const row = this.row(ref)
      const page = load(row)
      const at = sameTodo(page, id, expect)
      let next: AnyPage = structuredClone(page)
      if (!isRich(next) && needsRich(todosOf(page)[at]!)) next = toRich(next)
      const todos = todosOf(next)
      const todo = todos[at]!
      const changed = change(next, todo, (id, expect) => todos[sameTodo(page, id, expect)]!.id)
      return { row, page, next, todo: todo.id, changed }
    }
    const { row, next, changed } = find()
    if (!changed) return { page: this.summary(row.id), todo: id }
    const message = `${verb} a to-do on ${row.path}`
    const file = fileFor(row.path, row.archived === 1, isRich(next))
    const files = [...new Set([...filesOf(row.file), ...filesOf(file)])]
    let todo = id
    const { page } = await this.edit(actor, files, message, () => {
      const now = find()
      todo = now.todo
      this.putPage(now.next, now.row.path, now.row.archived === 1, actor)
      return { pageId: now.row.id, ...measure(now.page, now.next) }
    })
    return { page, todo }
  }

  // Sets a page's content back to what it was at a commit.
  async restorePage(actor: Actor, ref: string, commit: string, message?: string) {
    if (!/^[0-9a-f]{40}$/.test(commit)) throw new Invalid("commit must be a full 40-character hash")
    const row = this.row(ref)
    const source = await this.git().readAt(commit, row.file)
    if (source === null) {
      throw new NotFound(`Page "${row.path}" is not in commit ${commit.slice(0, 8)}.`)
    }
    const old = load({ file: row.file, source })
    if (old.id !== row.id)
      throw new Invalid(`The file at that commit is a different page (${old.id}).`)
    return this.updatePage(actor, row.id, {
      title: old.title,
      tags: old.tags,
      blocks: old.blocks as Array<Block> | Array<RichBlock>,
      message: message ?? `Restore ${row.path} to ${commit.slice(0, 8)}`,
    })
  }

  // Commits the actor's pending changes now.
  async saveVersion(actor: Actor, message?: string) {
    return this.commitAuthor(actor.userId, "explicit", message)
  }

  addAttachment(
    actor: Actor,
    att: {
      id: string
      key: string
      filename: string
      contentType: string
      size: number
      pageId: string | null
    },
  ) {
    const pageId = att.pageId ? this.row(att.pageId).id : null
    this.sql.exec(
      "INSERT INTO attachments VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
      att.id,
      att.key,
      att.filename,
      att.contentType,
      att.size,
      pageId,
      actor.name,
      now(),
    )
    return this.attachment(att.id)
  }

  listAttachments(page: string | null) {
    const pageId = page ? this.row(page).id : null
    return this.sql
      .exec<AttachmentRow>(
        `SELECT * FROM attachments ${pageId ? "WHERE page_id = ?" : ""} ORDER BY created_at DESC`,
        ...(pageId ? [pageId] : []),
      )
      .toArray()
      .map(attachmentOut)
  }

  attachment(id: string) {
    const row = this.sql
      .exec<AttachmentRow>("SELECT * FROM attachments WHERE id = ?", id)
      .toArray()[0]
    if (!row) throw new NotFound(`No attachment "${id}" in this Space.`)
    return attachmentOut(row)
  }

  // Recent commits with their trigger and size, for tuning the policy.
  commitLog(limit: number) {
    return this.sql.exec("SELECT * FROM commits ORDER BY rowid DESC LIMIT ?", limit).toArray()
  }

  // ── Internals ──

  private summary(id: string) {
    return this.listPages(true).find((p) => p.id === id)!
  }

  private putPage(page: AnyPage, path: string, archived: boolean, actor: Actor) {
    const source = isRich(page) ? writeRich(page) : writePage(page)
    const time = now()
    this.sql.exec(
      `INSERT INTO pages (id, path, file, title, source, archived, created_at, updated_at, updated_by)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
       ON CONFLICT (id) DO UPDATE SET path = excluded.path, file = excluded.file,
         title = excluded.title, source = excluded.source, archived = excluded.archived,
         updated_at = excluded.updated_at, updated_by = excluded.updated_by`,
      page.id,
      path,
      fileFor(path, archived, isRich(page)),
      page.title,
      source,
      archived ? 1 : 0,
      time,
      time,
      actor.name,
    )
    this.sql.exec("DELETE FROM pages_fts WHERE page_id = ?", page.id)
    this.sql.exec(
      "INSERT INTO pages_fts (page_id, title, body) VALUES (?, ?, ?)",
      page.id,
      page.title,
      markdownOf(page),
    )
  }

  // Applies one edit and records it as pending for its author. Other
  // authors' pending changes to the same files are sealed first, so a commit
  // never holds two authors' changes. They push after the edit, which stands
  // whether or not the push lands. Nothing awaits before `apply`, which is
  // synchronous and returns the page and the size of the change.
  private async edit(
    actor: Actor,
    files: Array<string>,
    message: string | undefined,
    apply: () => { pageId: string; blocks: number; bytes: number; notes?: Array<string> },
  ) {
    const others = this.sql
      .exec<{ author_id: string }>(
        `SELECT DISTINCT author_id FROM pending_files
         WHERE author_id != ? AND file IN (${files.map(() => "?").join(",")})`,
        actor.userId,
        ...files,
      )
      .toArray()
    const { pageId, blocks, bytes, notes } = this.ctx.storage.transactionSync(() => {
      for (const o of others) this.seal(o.author_id, "handoff")
      return apply()
    })
    const t = Date.now()
    this.sql.exec(
      `INSERT INTO pending (author_id, name, email, first_at, last_at, bytes, blocks, messages)
       VALUES (?, ?, ?, ?, ?, ?, ?, '[]')
       ON CONFLICT (author_id) DO UPDATE SET last_at = excluded.last_at, name = excluded.name,
         email = excluded.email, bytes = bytes + excluded.bytes, blocks = blocks + excluded.blocks`,
      actor.userId,
      actor.name,
      actor.email,
      t,
      t,
      bytes,
      blocks,
    )
    for (const file of files) {
      this.sql.exec(
        "INSERT OR IGNORE INTO pending_files (author_id, file) VALUES (?, ?)",
        actor.userId,
        file,
      )
    }
    if (message) this.addMessage(actor.userId, message)
    const pending = this.sql
      .exec<{ bytes: number; blocks: number }>(
        "SELECT bytes, blocks FROM pending WHERE author_id = ?",
        actor.userId,
      )
      .one()
    let committed: string | null = null
    const big = pending.bytes >= this.policy.maxBytes || pending.blocks >= this.policy.maxBlocks
    if (big && Date.now() >= this.retryAt) {
      // The edit is applied whether or not this commit lands: a failure is
      // logged, and the version waits for the retry.
      committed = await this.commitAuthor(actor.userId, "size").then(
        (r) => r.commit,
        () => null,
      )
    }
    // Sealed versions push in the background; the alarm retries what fails.
    if (others.length > 0 && Date.now() >= this.retryAt) {
      this.ctx.waitUntil(this.push().catch(() => {}))
    }
    await this.schedule()
    return { page: this.summary(pageId), committed, ...(notes?.length ? { notes } : {}) }
  }

  private addMessage(authorId: string, message: string) {
    const row = this.sql
      .exec<{ messages: string }>("SELECT messages FROM pending WHERE author_id = ?", authorId)
      .toArray()[0]
    if (!row) return
    const messages = JSON.parse(row.messages) as Array<string>
    if (!messages.includes(message)) messages.push(message)
    this.sql.exec(
      "UPDATE pending SET messages = ? WHERE author_id = ?",
      JSON.stringify(messages),
      authorId,
    )
  }

  private committing: Promise<unknown> = Promise.resolve()
  // After failed commits: how many in a row, and when the next automatic
  // try may run. Each failure doubles the wait, from the pause up to an hour,
  // so a repo that keeps refusing pushes isn't retried in a loop.
  private failures = 0
  private retryAt = 0

  // Seals one author's pending changes and pushes them, after any versions
  // sealed before. Returns the author's newest commit, if one was made.
  private async commitAuthor(
    authorId: string,
    trigger: string,
    subject?: string,
  ): Promise<{ commit: string | null; files: number }> {
    this.ctx.storage.transactionSync(() => this.seal(authorId, trigger, subject))
    const pushed = await this.push()
    return pushed.findLast((v) => v.authorId === authorId) ?? { commit: null, files: 0 }
  }

  // Turns an author's pending changes into a version: its files as they are
  // now and its commit message, kept here until it's pushed. The subject is
  // the save_version message, or the one edit message, or a summary of the
  // pages touched; the body lists the other messages.
  private seal(authorId: string, trigger: string, subject?: string) {
    const author = this.sql
      .exec<{
        name: string
        email: string
        bytes: number
        blocks: number
        messages: string
        last_at: number
      }>("SELECT * FROM pending WHERE author_id = ?", authorId)
      .toArray()[0]
    if (!author) return
    const fileRows = this.sql
      .exec<{ file: string }>("SELECT file FROM pending_files WHERE author_id = ?", authorId)
      .toArray()
    const files = new Map<string, string | null>()
    const titles: Array<string> = []
    for (const { file } of fileRows) {
      const row = this.sql.exec<PageRow>("SELECT * FROM pages WHERE file = ?", file).toArray()[0]
      // A rich page's .md is derived from its .json.
      const rich = row
        ? undefined
        : this.sql
            .exec<PageRow>("SELECT * FROM pages WHERE file = ?", file.replace(/\.md$/, ".json"))
            .toArray()[0]
      files.set(file, row ? row.source : rich ? `${richMarkdownFile(readRich(rich.source))}` : null)
      if (row && !titles.includes(row.title)) titles.push(row.title)
    }
    const messages = JSON.parse(author.messages) as Array<string>
    const summary =
      titles.length === 0
        ? `Edit ${files.size} file${files.size === 1 ? "" : "s"}`
        : titles.length === 1
          ? `Edit ${titles[0]}`
          : `Edit ${titles.length} pages`
    const first = subject ?? (messages.length === 1 ? messages[0]! : summary)
    const rest = messages.filter((m) => m !== first)
    const message = [
      first,
      "",
      ...(rest.length > 0 ? [...rest.map((m) => `- ${m}`), ""] : []),
      `Pages: ${titles.join(", ") || "(removed)"}`,
      "",
      `Notes-Trigger: ${trigger}`,
      `Notes-Size: ${author.blocks} blocks, ${author.bytes} bytes`,
    ].join("\n")
    const { id } = this.sql
      .exec<{ id: number }>(
        `INSERT INTO versions (author_id, name, email, trigger, message, bytes, blocks, last_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?) RETURNING id`,
        authorId,
        author.name,
        author.email,
        trigger,
        message,
        author.bytes,
        author.blocks,
        author.last_at,
      )
      .one()
    for (const [file, content] of files) {
      this.sql.exec("INSERT INTO version_files VALUES (?, ?, ?)", id, file, content)
    }
    this.sql.exec("DELETE FROM pending WHERE author_id = ?", authorId)
    this.sql.exec("DELETE FROM pending_files WHERE author_id = ?", authorId)
  }

  // Commits and pushes the versions sealed so far, oldest first, stopping at
  // the first that fails. Pushes run one at a time.
  private push() {
    const last = this.sql.exec<{ id: number | null }>("SELECT MAX(id) AS id FROM versions").one().id
    const run = this.committing.then(async () => {
      const pushed: Array<{ authorId: string; commit: string | null; files: number }> = []
      const versions = this.sql
        .exec<VersionRow>("SELECT * FROM versions WHERE id <= ? ORDER BY id", last ?? 0)
        .toArray()
      for (const v of versions) pushed.push(await this.pushVersion(v))
      return pushed
    })
    this.committing = run.catch(() => {})
    return run
  }

  private async pushVersion(v: VersionRow) {
    const files = new Map(
      this.sql
        .exec<{ file: string; content: string | null }>(
          "SELECT file, content FROM version_files WHERE version_id = ?",
          v.id,
        )
        .toArray()
        .map((f) => [f.file, f.content]),
    )
    const log = (oid: string | null, error: string | null) =>
      this.sql.exec(
        "INSERT INTO commits VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        oid,
        v.name,
        v.trigger,
        files.size,
        v.bytes,
        v.blocks,
        now(),
        error,
      )
    let oid: string | null
    try {
      oid = await this.git().commit(files, { name: v.name, email: v.email }, v.message)
    } catch (error) {
      console.error(
        JSON.stringify({
          event: "commit_failed",
          space: this.ref?.id,
          trigger: v.trigger,
          error: String(error),
        }),
      )
      log(null, String(error))
      this.failures++
      const wait = Math.min(this.policy.pauseMs * 2 ** (this.failures - 1), 3600_000)
      this.retryAt = Date.now() + wait
      await this.schedule()
      throw error
    }
    this.failures = 0
    this.retryAt = 0
    this.sql.exec("DELETE FROM versions WHERE id = ?", v.id)
    this.sql.exec("DELETE FROM version_files WHERE version_id = ?", v.id)
    log(oid, null)
    console.log(
      JSON.stringify({
        event: "commit",
        space: this.ref?.id,
        oid,
        trigger: v.trigger,
        author: v.email,
        files: files.size,
        blocks: v.blocks,
        bytes: v.bytes,
      }),
    )
    return { authorId: v.author_id, commit: oid, files: files.size }
  }

  // Sets the alarm for the next author whose changes come due, or for now
  // when a sealed version waits to push, but not before the retry time after
  // a failed commit.
  private async schedule() {
    const { pauseMs, maxAgeMs } = this.policy
    const due = this.sql
      .exec<{ due: number | null }>(
        `SELECT MIN(due) AS due FROM (
           SELECT MIN(last_at + ?, first_at + ?) AS due FROM pending
           UNION ALL SELECT ? FROM versions)`,
        pauseMs,
        maxAgeMs,
        Date.now(),
      )
      .one().due
    const next = due === null ? null : Math.max(due, this.retryAt)
    if (next === null) await this.ctx.storage.deleteAlarm()
    else await this.ctx.storage.setAlarm(next)
  }

  override async alarm() {
    const { pauseMs, maxAgeMs } = this.policy
    const t = Date.now()
    const due = this.sql
      .exec<{ author_id: string; trigger: string }>(
        `SELECT author_id, CASE WHEN first_at + ? <= ? THEN 'age' ELSE 'pause' END AS trigger
         FROM pending WHERE last_at + ? <= ? OR first_at + ? <= ?`,
        maxAgeMs,
        t,
        pauseMs,
        t,
        maxAgeMs,
        t,
      )
      .toArray()
    this.ctx.storage.transactionSync(() => {
      for (const { author_id, trigger } of due) this.seal(author_id, trigger)
    })
    await this.push().catch(() => {})
    await this.schedule()
  }
}

type VersionRow = {
  id: number
  author_id: string
  name: string
  email: string
  trigger: string
  message: string
  bytes: number
  blocks: number
  last_at: number
}

type AttachmentRow = {
  id: string
  key: string
  filename: string
  content_type: string
  size: number
  page_id: string | null
  created_by: string
  created_at: string
}

const attachmentOut = (row: AttachmentRow) => ({
  id: row.id,
  filename: row.filename,
  contentType: row.content_type,
  size: row.size,
  pageId: row.page_id,
  key: row.key,
  createdBy: row.created_by,
  createdAt: row.created_at,
})

// Whether an insert has been here already, by the ID its sender made.
const sent = (page: AnyPage, id: string | undefined) =>
  id !== undefined && (page.blocks as Array<{ id: string }>).some((b) => b.id === id)

// New blocks, the first with the sender's ID if it made one.
const named = <B extends { id: string }>(blocks: Array<B>, id: string | undefined) =>
  blocks.map((b, i) => (i === 0 && id !== undefined ? { ...b, id } : b))

function applyEdit(page: Page, edit: BlockEdit) {
  if ((edit.op === "replace" || edit.op === "insert") && edit.text === undefined) {
    throw new Invalid("This page is simple: give the block's Markdown as text.")
  }
  const index = (id: string) => {
    const i = page.blocks.findIndex((b) => b.id === id)
    if (i < 0) throw new Invalid(`No block "${id}" on this page.`)
    return i
  }
  // New blocks for inserted text, with IDs no block on the page has.
  const fresh = (text: string): Array<Block> =>
    assignIds([...page.blocks, ...splitBlocks(text).map((t) => ({ id: null, text: t }))]).slice(
      page.blocks.length,
    )
  switch (edit.op) {
    case "replace": {
      const i = expected(page, edit.block, edit.expect) ?? index(edit.block)
      const parts = splitBlocks(edit.text!)
      if (parts.length === 0) {
        page.blocks.splice(i, 1)
        return
      }
      // The first part keeps the block's ID; extra parts become new blocks.
      const extra = fresh(parts.slice(1).join("\n\n"))
      page.blocks.splice(i, 1, { id: edit.block, text: parts[0]! }, ...extra)
      return
    }
    case "insert": {
      if (sent(page, edit.id)) return
      const at = edit.after === null ? 0 : index(edit.after) + 1
      page.blocks.splice(at, 0, ...named(fresh(edit.text!), edit.id))
      return
    }
    case "delete":
      page.blocks.splice(expected(page, edit.block, edit.expect) ?? index(edit.block), 1)
      return
    case "move": {
      const [block] = page.blocks.splice(index(edit.block), 1)
      const at = edit.after === null ? 0 : index(edit.after) + 1
      page.blocks.splice(at, 0, block!)
      return
    }
  }
}

// With `expect`, the block's index, or a conflict when the block has changed
// or gone since the edit's author loaded it. Without, undefined.
function expected(page: Page, id: string, expect: string | undefined) {
  if (expect === undefined) return undefined
  const i = page.blocks.findIndex((b) => b.id === id)
  if (i < 0 || page.blocks[i]!.text !== expect) {
    throw new Invalid(
      `${CONFLICT} block "${id}" ${i < 0 ? "was deleted" : "changed"} since you loaded the page.`,
    )
  }
  return i
}

// A rich page's derived Markdown file: the simple format, marked as derived.
const richMarkdownFile = (page: RichPage) => {
  const simple = toSimple(page)
  return writePage({ ...simple, extra: { format: "rich", ...simple.extra } })
}

// A to-do's place among its page's, refused when it's gone or doesn't say what
// the caller read.
function sameTodo(page: AnyPage, id: string, expect?: string) {
  const at = todosOf(page).findIndex((t) => t.id === id)
  const text = todosOf(page)[at]?.text
  if (text === undefined || (expect !== undefined && text !== expect)) {
    throw new Invalid(
      `${CONFLICT} to-do "${id}" ${at < 0 ? "was deleted" : "changed"} since you loaded it.`,
    )
  }
  return at
}

// The to-dos on a page that say something.
const listed = (page: AnyPage) => {
  const todos = todosOf(page).filter((t) => t.text.trim())
  const ids = new Set(todos.map((t) => t.id))
  return todos.map(({ parent, ...t }): Todo => (parent && ids.has(parent) ? { ...t, parent } : t))
}

// Edits from a writer that doesn't know about to-dos' notes replace or delete
// blocks without a word about them: `silent` is the blocks such edits wrote.
// The notes stay with their to-do's words, or else with its block, and under a
// block that's no longer a to-do they stay as a paragraph. `notes: null`
// removes them.
function keepNotes(before: Array<RichBlock>, page: RichPage, silent: Set<string>) {
  type Noted = RichBlock & { text: string; notes?: Text }
  const noted = (b: RichBlock): b is Noted => b.type === "todo" && !!(b as Noted).notes
  const find = (id: string) => page.blocks.findIndex((b) => b.id === id)
  const open = (b: RichBlock | undefined) =>
    !!b && b.type === "todo" && !noted(b) && silent.has(b.id)
  const left = before.filter(noted).filter((old) => {
    const at = find(old.id)
    return at < 0 || silent.has(old.id)
  })
  const give = (at: number, old: Noted) => {
    page.blocks[at] = normalizeBlock({ ...page.blocks[at]!, notes: old.notes } as RichBlock)
  }
  // First those whose words are there, so none takes another's place.
  const lost = left.filter((old) => {
    const same = (b: RichBlock | undefined) => open(b) && (b as Noted).text === old.text
    const own = find(old.id)
    const at = same(page.blocks[own]) ? own : page.blocks.findIndex(same)
    if (at >= 0) give(at, old)
    return at < 0
  })
  for (const old of lost) {
    const at = find(old.id)
    if (at < 0) continue
    if (open(page.blocks[at])) give(at, old)
    else {
      const id = newBlockId(new Set(page.blocks.map((b) => b.id)))
      const text = { id, rev: 1, type: "paragraph", ...old.notes! } as RichBlock
      page.blocks.splice(at + 1, 0, normalizeBlock(text))
    }
  }
  // An older editor can move and rename a to-do as a delete and an
  // insert. Neither the ID nor the words tell us where its notes belong.
  if (lost.some((old) => find(old.id) < 0) && page.blocks.some(open))
    throw new Invalid(`${CONFLICT} update the app before moving and renaming a to-do with notes.`)
}

function applyRichEdit(page: RichPage, edit: BlockEdit, notes: Array<string>, silent: Set<string>) {
  const wrote = (blocks: Array<RichBlock>, values?: Array<Json>) =>
    blocks.forEach((b, i) => {
      if ("notes" in (values?.[i] ?? b)) silent.delete(b.id)
      else silent.add(b.id)
    })
  const index = (id: string) => {
    const i = page.blocks.findIndex((b) => b.id === id)
    if (i < 0) throw new Invalid(`No block "${id}" on this page.`)
    return i
  }
  const taken = () => new Set(page.blocks.map((b) => b.id))
  // A block's revision, or (as on simple pages) its Markdown, must match.
  const check = (id: string, rev: number | undefined, expect: string | undefined) => {
    if (rev === undefined && expect === undefined) return index(id)
    const i = page.blocks.findIndex((b) => b.id === id)
    const block = page.blocks[i]
    const stale =
      !block ||
      (rev !== undefined && block.rev !== rev) ||
      (expect !== undefined && richMarkdown({ ...page, blocks: [block] }) !== expect)
    if (stale) {
      throw new Invalid(
        `${CONFLICT} block "${id}" ${block ? "changed" : "was deleted"} since you loaded the page.`,
      )
    }
    return i
  }
  const fromJson = (value: Json, id: string, rev: number) => {
    if (typeof value.type !== "string") throw new Invalid("A block needs a type.")
    return normalizeBlock({ ...value, id, rev } as RichBlock)
  }
  switch (edit.op) {
    case "replace": {
      const i = check(edit.block, edit.rev, edit.expect)
      const old = page.blocks[i]!
      let next: Array<RichBlock>
      if (edit.value !== undefined) {
        next = [fromJson(edit.value, old.id, old.rev + 1)]
      } else if (edit.text !== undefined) {
        next = blocksFromMarkdown(edit.text, taken())
        if (next.length > 0) next[0] = { ...next[0]!, id: old.id, rev: old.rev + 1 }
        const had = ((old as { marks?: Array<{ type: string }> }).marks ?? []).filter((m) =>
          ["underline", "color"].includes(m.type),
        )
        if (had.length > 0 || old.type === "image") {
          notes.push(
            `Block "${old.id}" was replaced from Markdown, so formatting Markdown can't say was dropped.`,
          )
        }
      } else {
        throw new Invalid("A replace needs text (Markdown) or value (a block as JSON).")
      }
      wrote(next, edit.value && [edit.value])
      page.blocks.splice(i, 1, ...next)
      return
    }
    case "insert": {
      if (sent(page, edit.id)) return
      const at = edit.after === null ? 0 : index(edit.after) + 1
      const ids = taken()
      const blocks =
        edit.values !== undefined
          ? edit.values.map((v) => {
              const id = newBlockId(ids)
              ids.add(id)
              return fromJson(v, id, 1)
            })
          : blocksFromMarkdown(edit.text ?? "", ids)
      const made = named(blocks, edit.id)
      wrote(made, edit.values)
      page.blocks.splice(at, 0, ...made)
      return
    }
    case "delete":
      page.blocks.splice(check(edit.block, edit.rev, edit.expect), 1)
      return
    case "move": {
      const [block] = page.blocks.splice(index(edit.block), 1)
      const at = edit.after === null ? 0 : index(edit.after) + 1
      page.blocks.splice(at, 0, block!)
      return
    }
  }
}
