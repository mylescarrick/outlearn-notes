import { env } from "cloudflare:workers"
import { randomId } from "./format"
import type { UserProps } from "./env"
import { type Mark, normalizeMarks, type Text } from "./rich"
import type { Actor, BlockEdit, Space, SpaceRef, TodoChange } from "./space"

// Every operation on users, Spaces, pages and attachments. The MCP tools
// (src/mcp.ts) call these, and the app's HTTP API will too. Each one checks
// the caller's role on the Space in D1 before it touches the Space.

export type Role = "owner" | "editor" | "viewer"
export class Forbidden extends Error {}
export class Missing extends Error {}
export class BadInput extends Error {}

type SpaceRow = {
  id: string
  kind: "personal" | "team"
  name: string
  repo: string
  created_by: string
}

const now = () => new Date().toISOString()
const spaceStub = (spaceId: string) => {
  const ns = env.SPACE as unknown as DurableObjectNamespace<Space>
  return ns.get(ns.idFromName(spaceId))
}
const rank: Record<Role, number> = { viewer: 0, editor: 1, owner: 2 }

// Files up to this size can be sent inline (base64) through MCP.
export const INLINE_LIMIT = 5 * 1024 * 1024
// Signed upload URLs take files up to this size.
export const UPLOAD_LIMIT = 100 * 1024 * 1024

// The longest a to-do's notes can be sent as.
export const NOTES_LIMIT = 20_000

// A to-do's words on one line, with their marks still over the same words.
function oneLine({ text, marks }: Text): Text {
  let line = ""
  let length = 0
  const at = Array.from(text, (c) => {
    const before = length
    const space = /\s/.test(c)
    if (!space || (line && !line.endsWith(" "))) {
      line += space ? " " : c
      length++
    }
    return before
  })
  line = line.trimEnd()
  if (!line) throw new BadInput("A to-do needs text.")
  if (!marks) return { text: line }
  const moved = marks.map((m) => ({ ...m, from: at[m.from] ?? length, to: at[m.to] ?? length }))
  return { text: line, marks: normalizeMarks(moved, line) }
}

// ── Sign-in ──

// Records a sign-in, creating the user and their personal Space the first time.
export async function signIn(email: string, name: string): Promise<UserProps> {
  const lower = email.toLowerCase()
  const time = now()
  await env.DB.prepare(
    `INSERT INTO users (id, email, name, signed_in_at, created_at) VALUES (?, ?, ?, ?, ?)
     ON CONFLICT (email) DO UPDATE SET signed_in_at = excluded.signed_in_at`,
  )
    .bind(`u_${randomId(10)}`, lower, name, time, time)
    .run()
  const user = await env.DB.prepare("SELECT id, email, name FROM users WHERE email = ?")
    .bind(lower)
    .first<{ id: string; email: string; name: string }>()
  if (!user) throw new Error("user row missing after insert")
  const personal = await env.DB.prepare(
    "SELECT id FROM spaces WHERE kind = 'personal' AND created_by = ?",
  )
    .bind(user.id)
    .first()
  if (!personal) await createSpace(user.id, "personal", `${user.name}'s notes`)
  return { userId: user.id, email: user.email, name: user.name }
}

async function createSpace(userId: string, kind: "personal" | "team", name: string) {
  const id = `sp_${randomId(10)}`
  const repo = `${kind === "personal" ? "u" : "t"}-${id.slice(3)}`
  await env.ARTIFACTS.create(repo, { description: `${kind} Space ${id}: ${name}`.slice(0, 200) })
  const time = now()
  await env.DB.batch([
    env.DB.prepare(
      "INSERT INTO spaces (id, kind, name, repo, created_by, created_at) VALUES (?, ?, ?, ?, ?, ?)",
    ).bind(id, kind, name, repo, userId, time),
    env.DB.prepare(
      "INSERT INTO memberships (space_id, user_id, role, created_at) VALUES (?, ?, 'owner', ?)",
    ).bind(id, userId, time),
  ])
  return { id, kind, name, repo }
}

// ── The caller's operations ──

// `as` is who edits are recorded as, when that isn't the user themselves: their
// assistant has the user's access and its own name in the history.
export function operations(user: UserProps, origin: string, as?: Actor) {
  const actor: Actor = as ?? { userId: user.userId, name: user.name, email: user.email }

  // The Space and the caller's role on it, checked against `need`. "personal"
  // names the caller's personal Space.
  const open = async (spaceId: string, need: Role) => {
    const row = await env.DB.prepare(
      `SELECT s.id, s.kind, s.name, s.repo, s.created_by, m.role FROM spaces s
       JOIN memberships m ON m.space_id = s.id AND m.user_id = ?
       WHERE ${spaceId === "personal" ? "s.kind = 'personal' AND s.created_by = ?" : "s.id = ?"}`,
    )
      .bind(user.userId, spaceId === "personal" ? user.userId : spaceId)
      .first<SpaceRow & { role: Role }>()
    if (!row) throw new Missing(`No Space "${spaceId}" that you are a member of.`)
    if (rank[row.role] < rank[need]) {
      throw new Forbidden(
        `You are ${row.role === "viewer" ? "a viewer" : "an editor"} in "${row.name}"; this needs ${need}.`,
      )
    }
    const ref: SpaceRef = { id: row.id, repo: row.repo }
    const stub = spaceStub(row.id)
    await stub.setup(ref)
    return { space: row, stub }
  }

  return {
    user,

    async listSpaces() {
      const { results } = await env.DB.prepare(
        `SELECT s.id, s.kind, s.name, m.role,
           (SELECT COUNT(*) FROM memberships WHERE space_id = s.id) AS members
         FROM spaces s JOIN memberships m ON m.space_id = s.id AND m.user_id = ?
         ORDER BY s.kind = 'team', s.name`,
      )
        .bind(user.userId)
        .all()
      return results
    },

    async createTeamSpace(name: string) {
      const space = await createSpace(user.userId, "team", name)
      await open(space.id, "owner")
      return { id: space.id, kind: space.kind, name: space.name, role: "owner" }
    },

    async listMembers(spaceId: string) {
      const { space } = await open(spaceId, "viewer")
      const { results } = await env.DB.prepare(
        `SELECT u.email, u.name, m.role, u.signed_in_at IS NOT NULL AS signedIn FROM memberships m
         JOIN users u ON u.id = m.user_id WHERE m.space_id = ?
         ORDER BY CASE m.role WHEN 'owner' THEN 0 WHEN 'editor' THEN 1 ELSE 2 END, u.email`,
      )
        .bind(space.id)
        .all<{ signedIn: number }>()
      return results.map((r) => ({ ...r, signedIn: r.signedIn === 1 }))
    },

    // Adds or changes a member of a Team Space. Someone who has never signed
    // in gets a user row now and sees the Space when they first sign in.
    async addMember(spaceId: string, email: string, role: Role) {
      const { space } = await open(spaceId, "owner")
      if (space.kind !== "team") throw new BadInput("Personal Spaces can't have other members.")
      const lower = email.trim().toLowerCase()
      if (!/^[^@\s]+@[^@\s]+$/.test(lower))
        throw new BadInput(`"${email}" is not an email address.`)
      await env.DB.prepare(
        "INSERT INTO users (id, email, name, created_at) VALUES (?, ?, ?, ?) ON CONFLICT (email) DO NOTHING",
      )
        .bind(`u_${randomId(10)}`, lower, lower.split("@")[0], now())
        .run()
      const member = await env.DB.prepare("SELECT id FROM users WHERE email = ?")
        .bind(lower)
        .first<{ id: string }>()
      if (member!.id === user.userId && role !== "owner")
        await assertAnotherOwner(space.id, user.userId)
      await env.DB.prepare(
        `INSERT INTO memberships (space_id, user_id, role, created_at) VALUES (?, ?, ?, ?)
         ON CONFLICT (space_id, user_id) DO UPDATE SET role = excluded.role`,
      )
        .bind(space.id, member!.id, role, now())
        .run()
      return { space: space.id, email: lower, role }
    },

    async removeMember(spaceId: string, email: string) {
      const { space } = await open(spaceId, "owner")
      if (space.kind !== "team") throw new BadInput("Personal Spaces have no other members.")
      const member = await env.DB.prepare(
        `SELECT u.id, m.role FROM users u JOIN memberships m ON m.user_id = u.id AND m.space_id = ?
         WHERE u.email = ?`,
      )
        .bind(space.id, email.trim().toLowerCase())
        .first<{ id: string; role: Role }>()
      if (!member) throw new Missing(`${email} is not a member of "${space.name}".`)
      if (member.role === "owner") await assertAnotherOwner(space.id, member.id)
      await env.DB.prepare("DELETE FROM memberships WHERE space_id = ? AND user_id = ?")
        .bind(space.id, member.id)
        .run()
      return { space: space.id, removed: email }
    },

    // ── Pages ──

    async listPages(spaceId: string, includeArchived = false) {
      const { space, stub } = await open(spaceId, "viewer")
      return {
        space: { id: space.id, name: space.name },
        pages: await stub.listPages(includeArchived),
      }
    },

    async readPage(spaceId: string, page: string) {
      const { stub } = await open(spaceId, "viewer")
      return stub.readPage(page)
    },

    async createPage(
      spaceId: string,
      input: {
        path: string
        title: string
        markdown: string
        tags?: Array<string>
        format?: "simple" | "rich"
        message?: string
      },
    ) {
      const { stub } = await open(spaceId, "editor")
      return stub.createPage(actor, { ...input, tags: input.tags ?? [] })
    },

    async updatePage(
      spaceId: string,
      page: string,
      input: {
        title?: string
        tags?: Array<string>
        markdown?: string
        edits?: Array<BlockEdit>
        // Converts the page first (rich to simple refuses to lose formatting without force).
        format?: "simple" | "rich"
        force?: boolean
        message?: string
      },
    ) {
      if (input.markdown !== undefined && input.edits?.length) {
        throw new BadInput("Give either markdown (replaces the whole page) or edits, not both.")
      }
      const { stub } = await open(spaceId, "editor")
      const { format, force, ...change } = input
      let converted
      if (format !== undefined) {
        converted = await stub.convertPage(actor, page, format, force ?? false, input.message)
      }
      const rest =
        change.title !== undefined ||
        change.tags !== undefined ||
        change.markdown !== undefined ||
        (change.edits?.length ?? 0) > 0
      if (converted && !rest) return converted
      return stub.updatePage(actor, page, change)
    },

    async movePage(spaceId: string, page: string, to: string, message?: string) {
      const { stub } = await open(spaceId, "editor")
      return stub.movePage(actor, page, to, message)
    },

    async archivePage(spaceId: string, page: string, archived: boolean, message?: string) {
      const { stub } = await open(spaceId, "editor")
      return stub.setArchived(actor, page, archived, message)
    },

    // ── To-dos ──

    // The to-dos on the pages of one Space, or of every Space the caller is
    // in, grouped as the pages are. Spaces and pages without any are left out.
    async listTodos(spaceId?: string, includeDone = false) {
      const ids = spaceId
        ? [spaceId]
        : ((await this.listSpaces()) as Array<{ id: string }>).map((s) => s.id)
      const groups = await Promise.all(
        ids.map(async (id) => {
          const { space, stub } = await open(id, "viewer")
          return {
            space: { id: space.id, kind: space.kind, name: space.name },
            pages: await stub.listTodos(includeDone),
          }
        }),
      )
      return groups.filter((g) => g.pages.length > 0)
    },

    // `parent` is a to-do on `page` to put it under.
    async addTodo(
      spaceId: string,
      input: {
        text: string
        marks?: Array<Mark>
        notes?: Text
        id?: string
        page?: string
        topic?: string
        parent?: string
        parentExpect?: string
      },
    ) {
      if (input.page !== undefined && input.topic !== undefined) {
        throw new BadInput("Give either page or topic, not both.")
      }
      if (input.parent !== undefined && input.page === undefined) {
        throw new BadInput("Give the page the parent is on.")
      }
      const { notes, ...rest } = { ...input, ...oneLine(input) }
      const { space, stub } = await open(spaceId, "editor")
      const todo = notes?.text.trim() ? { ...rest, notes } : rest
      return { space: space.id, ...(await stub.addTodo(actor, todo)) }
    },

    async setTodo(spaceId: string, page: string, todo: string, expect: string, change: TodoChange) {
      const { text, marks, ...rest } = change
      if (marks && text === undefined) throw new BadInput("Give marks with the text they're on.")
      const words = text === undefined ? {} : oneLine({ text, ...(marks ? { marks } : {}) })
      const { space, stub } = await open(spaceId, "editor")
      const done = await stub.setTodo(actor, page, todo, expect, { ...rest, ...words })
      return { space: space.id, ...done }
    },

    async deleteTodo(
      spaceId: string,
      page: string,
      todo: string,
      expect: string,
      under = false,
      expectNotes = "",
    ) {
      const { space, stub } = await open(spaceId, "editor")
      return {
        space: space.id,
        ...(await stub.deleteTodo(actor, page, todo, expect, under, expectNotes)),
      }
    },

    // Searches one Space, or every Space the caller is in.
    async search(query: string, spaceId?: string, limit = 20) {
      const ids = spaceId
        ? [spaceId]
        : ((await this.listSpaces()) as Array<{ id: string }>).map((s) => s.id)
      const results = []
      for (const id of ids) {
        const { space, stub } = await open(id, "viewer")
        for (const hit of await stub.search(query, limit)) {
          results.push({ space: space.id, spaceName: space.name, ...hit })
        }
      }
      return results.slice(0, limit)
    },

    async pageHistory(spaceId: string, page: string, limit = 20) {
      const { stub } = await open(spaceId, "viewer")
      return stub.history(page, limit)
    },

    async restorePage(spaceId: string, page: string, commit: string, message?: string) {
      const { stub } = await open(spaceId, "editor")
      return stub.restorePage(actor, page, commit, message)
    },

    async saveVersion(spaceId: string, message?: string) {
      const { stub } = await open(spaceId, "editor")
      return stub.saveVersion(actor, message)
    },

    async commitLog(spaceId: string, limit = 20) {
      const { stub } = await open(spaceId, "viewer")
      return stub.commitLog(limit)
    },

    // ── Attachments ──

    async attachFile(
      spaceId: string,
      input: { filename: string; contentType: string; base64: string; page?: string },
    ) {
      const { space, stub } = await open(spaceId, "editor")
      const bytes = Uint8Array.from(atob(input.base64), (c) => c.charCodeAt(0))
      if (bytes.byteLength > INLINE_LIMIT) {
        throw new BadInput(`Inline files are limited to ${INLINE_LIMIT} bytes; use create_upload.`)
      }
      const id = `at_${randomId(8)}`
      const filename = safeFilename(input.filename)
      const key = `spaces/${space.id}/att/${id}/${filename}`
      // Check the page before storing anything.
      if (input.page) await stub.readPage(input.page)
      await env.ATTACHMENTS.put(key, bytes, { httpMetadata: { contentType: input.contentType } })
      const att = await stub.addAttachment(actor, {
        id,
        key,
        filename,
        contentType: input.contentType,
        size: bytes.byteLength,
        pageId: input.page ?? null,
      })
      return { ...publicAttachment(att), markdown: `![${filename}](att:${id})` }
    },

    // A URL the caller can PUT one file to within 15 minutes.
    async createUpload(
      spaceId: string,
      input: { filename: string; contentType: string; page?: string },
    ) {
      const { space, stub } = await open(spaceId, "editor")
      if (input.page) await stub.readPage(input.page)
      const id = `at_${randomId(8)}`
      const token = await sign({
        op: "put",
        space: space.id,
        att: id,
        filename: safeFilename(input.filename),
        contentType: input.contentType,
        page: input.page ?? null,
        actor,
        exp: Date.now() + 15 * 60_000,
      })
      return {
        id,
        uploadUrl: `${origin}/files/upload?t=${token}`,
        method: "PUT",
        maxBytes: UPLOAD_LIMIT,
        expiresInSeconds: 900,
        markdown: `![${input.filename}](att:${id})`,
      }
    },

    async listAttachments(spaceId: string, page?: string) {
      const { stub } = await open(spaceId, "viewer")
      return (await stub.listAttachments(page ?? null)).map(publicAttachment)
    },

    // The attachment's details, a download URL valid for 15 minutes, and its
    // bytes when it is small enough to return inline.
    async getAttachment(spaceId: string, id: string, inlineLimit: number) {
      const { space, stub } = await open(spaceId, "viewer")
      const att = await stub.attachment(id)
      const token = await sign({
        op: "get",
        space: space.id,
        att: id,
        key: att.key,
        exp: Date.now() + 15 * 60_000,
      })
      let bytes: Uint8Array | null = null
      if (att.size <= inlineLimit) {
        const object = await env.ATTACHMENTS.get(att.key)
        if (object) bytes = new Uint8Array(await object.arrayBuffer())
      }
      return { ...publicAttachment(att), downloadUrl: `${origin}/files/download?t=${token}`, bytes }
    },
  }
}

export type Operations = ReturnType<typeof operations>

async function assertAnotherOwner(spaceId: string, userId: string) {
  const other = await env.DB.prepare(
    "SELECT 1 FROM memberships WHERE space_id = ? AND role = 'owner' AND user_id != ?",
  )
    .bind(spaceId, userId)
    .first()
  if (!other) throw new BadInput("A Team Space needs at least one owner.")
}

const publicAttachment = <T extends { key: string }>({ key: _key, ...rest }: T) => rest

const safeFilename = (name: string) =>
  name
    .replace(/[^A-Za-z0-9._-]+/g, "-")
    .replace(/^[-.]+/, "")
    .slice(0, 100) || "file"

// ── Signed file URLs ──

type Signed =
  | { op: "get"; space: string; att: string; key: string; exp: number }
  | {
      op: "put"
      space: string
      att: string
      filename: string
      contentType: string
      page: string | null
      actor: Actor
      exp: number
    }

const b64url = (bytes: Uint8Array) =>
  btoa(String.fromCharCode(...bytes))
    .replace(/\+/g, "-")
    .replace(/\//g, "_")
    .replace(/=+$/, "")
const fromB64url = (s: string) =>
  Uint8Array.from(atob(s.replace(/-/g, "+").replace(/_/g, "/")), (c) => c.charCodeAt(0))

const signingKey = () =>
  crypto.subtle.importKey(
    "raw",
    fromB64url(env.URL_SIGNING_KEY.replace(/=+$/, "")),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign", "verify"],
  )

async function sign(payload: Signed) {
  const body = b64url(new TextEncoder().encode(JSON.stringify(payload)))
  const sig = await crypto.subtle.sign("HMAC", await signingKey(), new TextEncoder().encode(body))
  return `${body}.${b64url(new Uint8Array(sig))}`
}

async function verify(token: string): Promise<Signed | null> {
  const [body, sig] = token.split(".")
  if (!body || !sig) return null
  try {
    const ok = await crypto.subtle.verify(
      "HMAC",
      await signingKey(),
      fromB64url(sig),
      new TextEncoder().encode(body),
    )
    if (!ok) return null
    const payload = JSON.parse(new TextDecoder().decode(fromB64url(body))) as Signed
    return payload.exp > Date.now() ? payload : null
  } catch {
    return null
  }
}

// GET /files/download and PUT /files/upload, authorised by their signed token alone.
export async function handleFiles(request: Request, url: URL): Promise<Response> {
  const payload = await verify(url.searchParams.get("t") ?? "")
  const denied = new Response("Link expired or invalid", { status: 403 })
  if (url.pathname === "/files/download" && request.method === "GET") {
    if (payload?.op !== "get") return denied
    const object = await env.ATTACHMENTS.get(payload.key)
    if (!object) return new Response("Not found", { status: 404 })
    const headers = new Headers({
      "cache-control": "private, max-age=600",
      "x-content-type-options": "nosniff",
    })
    object.writeHttpMetadata(headers)
    headers.set("content-disposition", `attachment; filename="${payload.key.split("/").pop()}"`)
    return new Response(object.body, { headers })
  }
  if (url.pathname === "/files/upload" && request.method === "PUT") {
    if (payload?.op !== "put") return denied
    const length = Number(request.headers.get("content-length"))
    if (!request.body || !Number.isFinite(length) || length <= 0) {
      return new Response("Send the file as the body, with a Content-Length", { status: 411 })
    }
    if (length > UPLOAD_LIMIT) return new Response("File too large", { status: 413 })
    const key = `spaces/${payload.space}/att/${payload.att}/${payload.filename}`
    const stub = spaceStub(payload.space)
    try {
      await stub.attachment(payload.att)
      return new Response("This upload URL was already used", { status: 409 })
    } catch {}
    const stored = await env.ATTACHMENTS.put(key, request.body, {
      httpMetadata: { contentType: payload.contentType },
    })
    const att = await stub.addAttachment(payload.actor, {
      id: payload.att,
      key,
      filename: payload.filename,
      contentType: payload.contentType,
      size: stored?.size ?? length,
      pageId: payload.page,
    })
    return Response.json(publicAttachment(att), { status: 201 })
  }
  return new Response("Not found", { status: 404 })
}
