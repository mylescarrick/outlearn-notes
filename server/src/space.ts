import { DurableObject, env } from "cloudflare:workers"
import type { CommitPolicy } from "./env"
import {
  assignIds,
  type Block,
  newPageId,
  type Page,
  pageMarkdown,
  parsePage,
  SLUG,
  splitBlocks,
  writePage,
} from "./format"
import { type Author, SpaceRepo } from "./git"

// One Space: the single writer for its pages. Edits apply to the pages
// table at once, so readers see them immediately, and are committed to the
// Space's Artifacts repo in batches, one author per commit (README,
// "Commit batching").

export type SpaceRef = { id: string; repo: string }
export type Actor = { userId: string; name: string; email: string }

// `expect`, when given, is the block's text the edit was based on: if the
// block has changed since, the edit is refused (CONFLICT) instead of
// overwriting someone else's change.
export type BlockEdit =
  | { op: "replace"; block: string; text: string; expect?: string | undefined }
  | { op: "insert"; after: string | null; text: string }
  | { op: "delete"; block: string; expect?: string | undefined }
  | { op: "move"; block: string; after: string | null }

// Starts the message of an edit refused because its block changed. It's the
// message, not the class, that survives a Durable Object RPC.
export const CONFLICT = "Conflict:"

export type PageSummary = {
  id: string
  path: string
  title: string
  archived: boolean
  updatedAt: string
}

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

const fileFor = (path: string, archived: boolean) => `${archived ? "archive" : "pages"}/${path}.md`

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
const measure = (before: Page | null, after: Page | null) => {
  const old = new Map((before?.blocks ?? []).map((b) => [b.id, b.text]))
  const now = new Map((after?.blocks ?? []).map((b) => [b.id, b.text]))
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
      if (!file.endsWith(".md")) continue
      let page: Page
      try {
        page = parsePage(source)
      } catch {
        continue
      }
      const path = file.replace(/^(pages|archive)\//, "").replace(/\.md$/, "")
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
    const page = parsePage(row.source)
    return {
      id: row.id,
      path: row.path,
      title: row.title,
      tags: page.tags,
      archived: row.archived === 1,
      updatedAt: row.updated_at,
      updatedBy: row.updated_by,
      blocks: page.blocks,
      markdown: pageMarkdown(page),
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

  async history(ref: string, limit: number) {
    const row = this.row(ref)
    const commits = await this.git().history(row.file, limit)
    const pending = this.sql
      .exec<{ name: string; email: string; last_at: number }>(
        `SELECT p.name, p.email, p.last_at FROM pending p
         JOIN pending_files f ON f.author_id = p.author_id WHERE f.file = ?`,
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
    input: { path: string; title: string; markdown: string; tags: Array<string>; message?: string },
  ) {
    checkPath(input.path)
    const file = fileFor(input.path, false)
    return this.edit(actor, [file], input.message ?? `Create ${input.path}`, () => {
      if (this.sql.exec("SELECT 1 FROM pages WHERE file = ?", file).toArray().length > 0) {
        throw new Invalid(`A page already exists at "${input.path}".`)
      }
      const page: Page = {
        id: newPageId(),
        title: input.title,
        tags: input.tags,
        extra: {},
        blocks: assignIds(splitBlocks(input.markdown).map((text) => ({ id: null, text }))),
      }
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
      blocks?: Array<Block>
      message?: string
    },
  ) {
    const { file } = this.row(ref)
    return this.edit(actor, [file], input.message, () => {
      const row = this.row(ref)
      const before = parsePage(row.source)
      const page: Page = structuredClone(before)
      if (input.title !== undefined) page.title = input.title
      if (input.tags !== undefined) page.tags = input.tags
      if (input.blocks !== undefined) page.blocks = assignIds(input.blocks)
      if (input.markdown !== undefined) {
        page.blocks = assignIds(splitBlocks(input.markdown).map((text) => ({ id: null, text })))
      }
      for (const edit of input.edits ?? []) applyEdit(page, edit)
      this.putPage(page, row.path, row.archived === 1, actor)
      return { pageId: row.id, ...measure(before, page) }
    })
  }

  // Moves a page and the pages under it to a new path.
  movePage(actor: Actor, ref: string, to: string, message?: string) {
    checkPath(to)
    const plan = () => {
      const row = this.row(ref)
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
        return { row: r, path, file: fileFor(path, r.archived === 1) }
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
    const files = first.moves.flatMap((m) => [m.row.file, m.file])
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

  setArchived(actor: Actor, ref: string, archived: boolean, message?: string) {
    const row = this.row(ref)
    const file = fileFor(row.path, archived)
    const verb = archived ? "Archive" : "Unarchive"
    return this.edit(actor, [row.file, file], message ?? `${verb} ${row.path}`, () => {
      const current = this.row(row.id)
      if ((current.archived === 1) === archived) return { pageId: row.id, blocks: 0, bytes: 0 }
      if (this.sql.exec("SELECT 1 FROM pages WHERE file = ?", file).toArray().length > 0) {
        throw new Invalid(`A page already exists at "${row.path}"; move one of them first.`)
      }
      this.sql.exec(
        "UPDATE pages SET archived = ?, file = ?, updated_at = ?, updated_by = ? WHERE id = ?",
        archived ? 1 : 0,
        file,
        now(),
        actor.name,
        row.id,
      )
      return { pageId: row.id, blocks: 1, bytes: 0 }
    })
  }

  // Sets a page's content back to what it was at a commit.
  async restorePage(actor: Actor, ref: string, commit: string, message?: string) {
    if (!/^[0-9a-f]{40}$/.test(commit)) throw new Invalid("commit must be a full 40-character hash")
    const row = this.row(ref)
    const source = await this.git().readAt(commit, row.file)
    if (source === null) {
      throw new NotFound(`Page "${row.path}" is not in commit ${commit.slice(0, 8)}.`)
    }
    const old = parsePage(source)
    if (old.id !== row.id)
      throw new Invalid(`The file at that commit is a different page (${old.id}).`)
    return this.updatePage(actor, row.id, {
      title: old.title,
      tags: old.tags,
      blocks: old.blocks,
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

  private putPage(page: Page, path: string, archived: boolean, actor: Actor) {
    const source = writePage(page)
    const time = now()
    this.sql.exec(
      `INSERT INTO pages (id, path, file, title, source, archived, created_at, updated_at, updated_by)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
       ON CONFLICT (id) DO UPDATE SET path = excluded.path, file = excluded.file,
         title = excluded.title, source = excluded.source, archived = excluded.archived,
         updated_at = excluded.updated_at, updated_by = excluded.updated_by`,
      page.id,
      path,
      fileFor(path, archived),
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
      pageMarkdown(page),
    )
  }

  // Applies one edit and records it as pending for its author. Other
  // authors' pending changes to the same files are committed first, so a
  // commit never holds two authors' changes. `apply` runs after those
  // commits, synchronously, and returns the page and the size of the change.
  private async edit(
    actor: Actor,
    files: Array<string>,
    message: string | undefined,
    apply: () => { pageId: string; blocks: number; bytes: number },
  ) {
    const others = () =>
      this.sql
        .exec<{ author_id: string }>(
          `SELECT DISTINCT author_id FROM pending_files
           WHERE author_id != ? AND file IN (${files.map(() => "?").join(",")})`,
          actor.userId,
          ...files,
        )
        .toArray()
    // A loop, because a third author may edit while a handoff commit pushes.
    for (let other = others(); other.length > 0; other = others()) {
      for (const o of other) await this.commitAuthor(o.author_id, "handoff")
    }
    const { pageId, blocks, bytes } = apply()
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
      committed = (await this.commitAuthor(actor.userId, "size")).commit
    }
    await this.schedule()
    return { page: this.summary(pageId), committed }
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

  // Commits one author's pending changes and pushes them. Commits run one at
  // a time; edits that arrive during a push stay pending for the next one.
  private commitAuthor(
    authorId: string,
    trigger: string,
    subject?: string,
  ): Promise<{ commit: string | null; files: number }> {
    const run = this.committing.then(() => this.commitNow(authorId, trigger, subject))
    this.committing = run.catch(() => {})
    return run
  }

  // The subject is the save_version message, or the one edit message, or a
  // summary of the pages touched; the body lists the other messages.
  private async commitNow(authorId: string, trigger: string, subject?: string) {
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
    if (!author) return { commit: null, files: 0 }
    const fileRows = this.sql
      .exec<{ file: string }>("SELECT file FROM pending_files WHERE author_id = ?", authorId)
      .toArray()
    const files = new Map<string, string | null>()
    const titles: Array<string> = []
    for (const { file } of fileRows) {
      const row = this.sql.exec<PageRow>("SELECT * FROM pages WHERE file = ?", file).toArray()[0]
      files.set(file, row ? row.source : null)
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
    const lastAt = author.last_at
    const gitAuthor: Author = { name: author.name, email: author.email }
    let oid: string | null = null
    try {
      oid = await this.git().commit(files, gitAuthor, message)
    } catch (error) {
      console.error(
        JSON.stringify({
          event: "commit_failed",
          space: this.ref?.id,
          trigger,
          error: String(error),
        }),
      )
      this.sql.exec(
        "INSERT INTO commits VALUES (NULL, ?, ?, ?, ?, ?, ?, ?)",
        author.name,
        trigger,
        files.size,
        author.bytes,
        author.blocks,
        now(),
        String(error),
      )
      this.failures++
      const wait = Math.min(this.policy.pauseMs * 2 ** (this.failures - 1), 3600_000)
      this.retryAt = Date.now() + wait
      await this.schedule()
      throw error
    }
    this.failures = 0
    this.retryAt = 0
    // Clear what was committed. If the author edited again during the push,
    // keep those files pending as a new batch.
    const latest = this.sql
      .exec<{ last_at: number }>("SELECT last_at FROM pending WHERE author_id = ?", authorId)
      .toArray()[0]
    if (latest && latest.last_at === lastAt) {
      this.sql.exec("DELETE FROM pending WHERE author_id = ?", authorId)
      this.sql.exec("DELETE FROM pending_files WHERE author_id = ?", authorId)
    } else {
      this.sql.exec(
        "UPDATE pending SET first_at = last_at, bytes = 0, blocks = 0, messages = '[]' WHERE author_id = ?",
        authorId,
      )
    }
    this.sql.exec(
      "INSERT INTO commits VALUES (?, ?, ?, ?, ?, ?, ?, NULL)",
      oid,
      author.name,
      trigger,
      files.size,
      author.bytes,
      author.blocks,
      now(),
    )
    console.log(
      JSON.stringify({
        event: "commit",
        space: this.ref?.id,
        oid,
        trigger,
        author: author.email,
        files: files.size,
        blocks: author.blocks,
        bytes: author.bytes,
      }),
    )
    return { commit: oid, files: files.size }
  }

  // Sets the alarm for the next author whose changes come due, but not
  // before the retry time after a failed commit.
  private async schedule() {
    const { pauseMs, maxAgeMs } = this.policy
    const due = this.sql
      .exec<{ due: number | null }>(
        "SELECT MIN(MIN(last_at + ?, first_at + ?)) AS due FROM pending",
        pauseMs,
        maxAgeMs,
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
    for (const { author_id, trigger } of due) {
      await this.commitAuthor(author_id, trigger).catch(() => {})
    }
    await this.schedule()
  }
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

function applyEdit(page: Page, edit: BlockEdit) {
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
      const parts = splitBlocks(edit.text)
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
      const at = edit.after === null ? 0 : index(edit.after) + 1
      page.blocks.splice(at, 0, ...fresh(edit.text))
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
