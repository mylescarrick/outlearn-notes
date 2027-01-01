import { expect, setDefaultTimeout, test } from "bun:test"
import { mkdtempSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { parsePage } from "../src/format"
import { SpaceRepo } from "../src/git"
import { mcpClient, signIn, startWorker } from "./worker"

// End to end, as a client sees it: OAuth sign-in, MCP tools over HTTP, and
// the commits that land in each Space's (local) Artifacts repo. A short
// pause makes the batching observable.

setDefaultTimeout(30_000)
const PAUSE = 1500
const { mf, db, origin } = await startWorker({
  policy: { pauseMs: PAUSE, maxAgeMs: 60_000, maxBytes: 2048 },
})
const myles = await mcpClient(origin, await signIn(origin))
const sam = await mcpClient(origin, await signIn(origin, "sam@example.com"))
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms))

test("release checks can identify the Worker without access to private data", async () => {
  const home = await fetch(origin)
  expect(home.status).toBe(200)
  expect(home.headers.get("x-guillam-revision")).toBe("test-revision")
  expect((await fetch(`${origin}/mcp/api/assistant`)).status).toBe(401)
})

// A fresh clone of a Space's repo with a read token, as a person would make one.
async function clone(spaceId: string) {
  const { repo } = (await db
    .prepare("SELECT repo FROM spaces WHERE id = ?")
    .bind(spaceId)
    .first<{ repo: string }>())!
  const bindings = await mf.getBindings<{ ARTIFACTS: Artifacts }>()
  const handle = await bindings.ARTIFACTS.get(repo)
  const info = await handle.info()
  const token = await handle.createToken("read", 600)
  const dir = mkdtempSync(join(tmpdir(), "notes-clone-"))
  // Async: the local git server runs in this process.
  const git = async (...args: Array<string>) => {
    const run = Bun.spawn(
      ["git", "-c", `http.extraHeader=Authorization: Bearer ${token.plaintext}`, ...args],
      {
        cwd: dir,
        stderr: "pipe",
      },
    )
    const stdout = await new Response(run.stdout).text()
    if ((await run.exited) !== 0)
      throw new Error(`git ${args.join(" ")}: ${await new Response(run.stderr).text()}`)
    return stdout
  }
  await git("clone", "-q", info.remote, ".")
  const log = await git(
    "log",
    "--format=@@%H%x09%ae%x09%s%x09%(trailers:key=Notes-Trigger,valueonly,separator=)",
    "--name-only",
  )
  return {
    log: () =>
      log
        .split("@@")
        .filter(Boolean)
        .map((entry) => {
          const [head, ...files] = entry.trim().split("\n").filter(Boolean)
          const [oid, email, subject, trigger] = head!.split("\t")
          return { oid, email, subject, trigger, files }
        }),
    file: (path: string, at = "HEAD") => git("show", `${at}:${path}`),
  }
}

// Deletes a Space's repo, so its pushes fail until `restore` makes it again.
async function breakPushes(spaceId: string) {
  const { repo } = (await db
    .prepare("SELECT repo FROM spaces WHERE id = ?")
    .bind(spaceId)
    .first<{ repo: string }>())!
  const bindings = await mf.getBindings<{ ARTIFACTS: Artifacts }>()
  await bindings.ARTIFACTS.delete(repo)
  return { restore: () => bindings.ARTIFACTS.create(repo) }
}

test("the iPhone app signs in through its own scheme", async () => {
  const token = await signIn(origin, undefined, "education.outlearn.notes:/callback")
  const me = await fetch(`${origin}/mcp/api/me`, { headers: { authorization: `Bearer ${token}` } })
  expect(me.status).toBe(200)
})

test("first sign-in creates a personal Space; /mcp needs a token", async () => {
  const spaces = (await myles.call("list_spaces")).json
  expect(spaces).toEqual([expect.objectContaining({ kind: "personal", role: "owner", members: 1 })])
  const anonymous = await fetch(`${origin}/mcp`, { method: "POST", body: "{}" })
  expect(anonymous.status).toBe(401)
  expect(anonymous.headers.get("www-authenticate")).toContain("resource_metadata")
})

test("pages: blocks keep their IDs through edits, moves, archive and search", async () => {
  const created = (
    await myles.call("create_page", {
      space: "personal",
      path: "projects",
      title: "Projects",
      markdown: "Intro paragraph.\n\n- one\n- two\n\n```\ncode\n```",
      tags: ["work"],
    })
  ).json
  expect(created.committed).toBeNull()
  await myles.call("create_page", {
    space: "personal",
    path: "projects/notes-app",
    title: "Notes app",
    markdown: "Child page about rune.",
  })

  const read = (await myles.call("read_page", { space: "personal", page: "projects" })).json
  expect(read.blocks.map((b: { text: string }) => b.text)).toEqual([
    "Intro paragraph.",
    "- one\n- two",
    "```\ncode\n```",
  ])
  const [intro, list, code] = read.blocks.map((b: { id: string }) => b.id)

  await myles.call("update_page", {
    space: "personal",
    page: created.page.id,
    edits: [
      { op: "replace", block: intro, text: "New intro." },
      { op: "insert", after: list, text: "Inserted after the list." },
      { op: "move", block: code, after: null },
      { op: "delete", block: list },
    ],
  })
  const after = (await myles.call("read_page", { space: "personal", page: "projects" })).json
  expect(after.blocks.map((b: { text: string }) => b.text)).toEqual([
    "```\ncode\n```",
    "New intro.",
    "Inserted after the list.",
  ])
  expect(after.blocks[0].id).toBe(code)
  expect(after.blocks[1].id).toBe(intro)
  expect([intro, list, code]).not.toContain(after.blocks[2].id)

  const bad = await myles
    .call("update_page", {
      space: "personal",
      page: "projects",
      edits: [{ op: "delete", block: "zzzz" }],
    })
    .catch((e: Error) => e.message)
  expect(bad).toContain('No block "zzzz"')

  // Moving a page moves the pages under it.
  await myles.call("move_page", { space: "personal", page: "projects", to: "work" })
  const paths = (await myles.call("list_pages", { space: "personal" })).json.pages.map(
    (p: { path: string }) => p.path,
  )
  expect(paths).toEqual(["work", "work/notes-app"])

  expect((await myles.call("search", { query: "rune" })).json).toEqual([
    expect.objectContaining({
      path: "work/notes-app",
      title: "Notes app",
      snippet: expect.stringContaining("**rune**"),
    }),
  ])
  await myles.call("archive_page", { space: "personal", page: "work/notes-app" })
  expect((await myles.call("search", { query: "rune" })).json).toEqual([])
  expect((await myles.call("list_pages", { space: "personal" })).json.pages).toHaveLength(1)
  await myles.call("archive_page", { space: "personal", page: "work/notes-app", archived: false })
  expect((await myles.call("list_pages", { space: "personal" })).json.pages).toHaveLength(2)
})

test("edits commit after a pause, as one commit per author, with the real files", async () => {
  // Everything above is still pending: the pause hasn't passed between calls.
  const personal = (await myles.call("list_spaces")).json[0].id
  await sleep(PAUSE + 1500)
  const history = (await myles.call("page_history", { space: "personal", page: "work" })).json
  expect(history.pendingChanges).toEqual([])
  expect(history.commits).toHaveLength(1)
  expect(history.commits[0].message).toContain("Notes-Trigger: pause")

  const repo = await clone(personal)
  const log = repo.log()
  expect(log).toHaveLength(1)
  expect(log[0]!.email).toBe("myles@example.com")
  // The moved and unarchived pages are where they are now, and nowhere else.
  expect(log[0]!.files.sort()).toEqual(["pages/work.md", "pages/work/notes-app.md"])
  const page = parsePage(await repo.file("pages/work.md"))
  expect(page.title).toBe("Projects")
  expect(page.tags).toEqual(["work"])
  expect(page.blocks.map((b) => b.text)).toEqual([
    "```\ncode\n```",
    "New intro.",
    "Inserted after the list.",
  ])
})

test("a large edit commits at once; save_version commits with its message", async () => {
  const big = Array.from(
    { length: 30 },
    (_, i) => `Paragraph ${i} ${"lorem ipsum ".repeat(8)}`,
  ).join("\n\n")
  const created = (
    await myles.call("create_page", { space: "personal", path: "big", title: "Big", markdown: big })
  ).json
  expect(created.committed).toMatch(/^[0-9a-f]{40}$/)

  await myles.call("update_page", { space: "personal", page: "big", title: "Big page" })
  const saved = (
    await myles.call("save_version", { space: "personal", message: "Rename the big page" })
  ).json
  expect(saved.commit).toMatch(/^[0-9a-f]{40}$/)
  const commits = (await myles.call("page_history", { space: "personal", page: "big" })).json
    .commits
  expect(commits.map((c: { message: string }) => c.message.split("\n")[0])).toEqual([
    "Rename the big page",
    "Create big",
  ])
  expect(commits[0].message).toContain("Notes-Trigger: explicit")
  expect(commits[1].message).toContain("Notes-Trigger: size")

  // restore_page puts the old title back as a new edit.
  await myles.call("restore_page", { space: "personal", page: "big", commit: commits[1].commit })
  expect((await myles.call("read_page", { space: "personal", page: "big" })).json.title).toBe("Big")

  // A Space whose Durable Object restarted starts from a fresh clone, and its
  // next commit still lands on top of the history.
  const personal = (await myles.call("list_spaces")).json[0].id
  const { repo } = (await db
    .prepare("SELECT repo FROM spaces WHERE id = ?")
    .bind(personal)
    .first<{ repo: string }>())!
  const bindings = await mf.getBindings<{ ARTIFACTS: Artifacts }>()
  const handle = await bindings.ARTIFACTS.get(repo)
  const restarted = new SpaceRepo(
    async () =>
      ({
        info: () => handle.info(),
        createToken: (scope: "read" | "write", ttl: number) => handle.createToken(scope, ttl),
        [Symbol.dispose]() {},
      }) as unknown as ArtifactsRepo,
  )
  const author = { name: "Myles", email: "myles@example.com" }
  await restarted.commit(new Map([["after-restart.md", "Hi\n"]]), author, "After a restart")
  const subjects = (await clone(personal)).log().map((c) => c.subject)
  expect(subjects[0]).toBe("After a restart")
  expect(subjects).toContain("Create big")
})

test("team Spaces: roles are enforced, and authors never share a commit", async () => {
  const team = (await myles.call("create_team_space", { name: "Notes team" })).json
  expect(await sam.call("list_pages", { space: team.id }).catch((e: Error) => e.message)).toContain(
    "No Space",
  )

  await myles.call("add_member", { space: team.id, email: "Sam@Example.com", role: "viewer" })
  expect((await sam.call("list_spaces")).json.map((s: { name: string }) => s.name)).toContain(
    "Notes team",
  )
  await myles.call("create_page", {
    space: team.id,
    path: "plan",
    title: "Plan",
    markdown: "Myles wrote this.",
  })
  expect((await sam.call("read_page", { space: team.id, page: "plan" })).json.markdown).toBe(
    "Myles wrote this.",
  )
  expect(
    await sam
      .call("update_page", { space: team.id, page: "plan", markdown: "nope" })
      .catch((e: Error) => e.message),
  ).toContain("viewer")
  expect(
    await sam
      .call("add_member", { space: team.id, email: "x@example.com" })
      .catch((e: Error) => e.message),
  ).toContain("needs owner")
  expect(
    await myles
      .call("add_member", { space: "personal", email: "sam@example.com" })
      .catch((e: Error) => e.message),
  ).toContain("Personal Spaces")
  expect(
    await myles
      .call("remove_member", { space: team.id, email: "myles@example.com" })
      .catch((e: Error) => e.message),
  ).toContain("at least one owner")

  // Sam edits the page Myles has pending: Myles's change is committed first.
  await myles.call("add_member", { space: team.id, email: "sam@example.com", role: "editor" })
  await sam.call("update_page", {
    space: team.id,
    page: "plan",
    markdown: "Myles wrote this.\n\nSam added this.",
  })
  await sam.call("save_version", { space: team.id })
  const log = (await clone(team.id)).log()
  expect(log.map((c) => [c.email, c.trigger])).toEqual([
    ["sam@example.com", "explicit"],
    ["myles@example.com", "handoff"],
  ])
  const members = (await sam.call("list_members", { space: team.id })).json
  expect(members).toEqual([
    expect.objectContaining({ email: "myles@example.com", role: "owner" }),
    expect.objectContaining({ email: "sam@example.com", role: "editor" }),
  ])
  await myles.call("remove_member", { space: team.id, email: "sam@example.com" })
  expect(
    await sam.call("read_page", { space: team.id, page: "plan" }).catch((e: Error) => e.message),
  ).toContain("No Space")
})

test("attachments: inline, upload URL and download URL", async () => {
  const png =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
  const att = (
    await myles.call("attach_file", {
      space: "personal",
      filename: "dot.png",
      content_type: "image/png",
      base64: png,
      page: "big",
    })
  ).json
  expect(att.markdown).toBe(`![dot.png](att:${att.id})`)
  const got = await myles.call("get_attachment", { space: "personal", id: att.id })
  expect(got.content[1]).toEqual({ type: "image", data: png, mimeType: "image/png" })
  const download = await fetch(got.json.downloadUrl)
  expect(Buffer.from(await download.arrayBuffer()).toString("base64")).toBe(png)

  const upload = (
    await myles.call("create_upload", {
      space: "personal",
      filename: "notes.txt",
      content_type: "text/plain",
    })
  ).json
  const put = await fetch(upload.uploadUrl, { method: "PUT", body: "hello from an upload" })
  expect(put.status).toBe(201)
  expect((await fetch(upload.uploadUrl, { method: "PUT", body: "again" })).status).toBe(409)
  const text = await myles.call("get_attachment", { space: "personal", id: upload.id })
  expect(text.content[1]).toEqual({ type: "text", text: "hello from an upload" })
  expect(
    (await myles.call("list_attachments", { space: "personal", page: "big" })).json,
  ).toHaveLength(1)

  // Tampered or other people's links don't work; Sam can't read Myles's Space.
  const url = new URL(got.json.downloadUrl)
  const [body, sig] = url.searchParams.get("t")!.split(".")
  url.searchParams.set(
    "t",
    `${body}.${sig!.slice(0, 10)}${sig![10] === "A" ? "B" : "A"}${sig!.slice(11)}`,
  )
  const forged = url.href
  expect((await fetch(forged)).status).toBe(403)
  expect(
    await sam
      .call("get_attachment", { space: (await myles.call("list_spaces")).json[0].id, id: att.id })
      .catch((e: Error) => e.message),
  ).toContain("No Space")
})

test("pages are MCP resources", async () => {
  const { resources } = await myles.client.listResources()
  const big = resources.find((r) => r.name.endsWith(": Big"))!
  expect(big.uri).toMatch(/^notes:\/\/sp_[a-z0-9]+\/pg_[a-z0-9]+$/)
  const { contents } = await myles.client.readResource({ uri: big.uri })
  expect((contents[0] as { text: string }).text).toStartWith("# Big\n\nParagraph 0")
})

test("the app's JSON API reads Spaces and pages with the same token as /mcp", async () => {
  const token = await signIn(origin)
  const get = async (path: string, init?: RequestInit) => {
    const res = await fetch(`${origin}/mcp/api/${path}`, {
      ...init,
      headers: { authorization: `Bearer ${token}` },
    })
    return { status: res.status, json: (await res.json()) as any }
  }
  expect((await get("me")).json).toMatchObject({ email: "myles@example.com" })
  const spaces = (await get("spaces")).json
  expect(spaces.map((s: { kind: string; name: string }) => [s.kind, s.name])).toEqual([
    ["personal", "myles's notes"],
    ["team", "Notes team"],
  ])
  const team = spaces[1].id
  await myles.call("create_page", {
    space: team,
    path: "plan/next-steps",
    title: "Next steps",
    markdown: "# Next\n\n- one\n- two",
  })
  const pages = (await get(`spaces/${team}/pages`)).json
  expect(pages.pages.map((p: { path: string }) => p.path)).toEqual(["plan", "plan/next-steps"])

  // A nested path, with its slash plain or encoded, and the page ID all read the page.
  const page = (await get(`spaces/${team}/pages/plan/next-steps`)).json
  expect(page).toMatchObject({ title: "Next steps", markdown: "# Next\n\n- one\n- two" })
  expect(page.blocks.map((b: { text: string }) => b.text)).toEqual(["# Next", "- one\n- two"])
  expect((await get(`spaces/${team}/pages/plan%2Fnext-steps`)).json.id).toBe(page.id)
  expect((await get(`spaces/${team}/pages/${page.id}`)).json.path).toBe("plan/next-steps")
  expect((await get("spaces/personal/pages")).json.pages.length).toBeGreaterThan(0)

  // Search matches words as prefixes, across Spaces or in one.
  const hits = (await get("search?q=Nex%20ste")).json
  expect(hits).toEqual([
    expect.objectContaining({
      space: team,
      id: page.id,
      path: "plan/next-steps",
      title: "Next steps",
    }),
  ])
  expect((await get(`search?q=next&space=${spaces[0].id}`)).json).toEqual([])
  expect((await get("search?q=")).json).toEqual([])

  expect(await get(`spaces/${team}/pages/nope`)).toEqual({
    status: 404,
    json: { error: 'No page "nope" in this Space.' },
  })
  // Sam's personal Space isn't Myles's to read.
  const samsSpace = (await sam.call("list_spaces")).json[0].id
  expect((await get(`spaces/${samsSpace}/pages`)).status).toBe(404)
  expect((await get("spaces", { method: "POST" })).status).toBe(404)
  expect((await fetch(`${origin}/mcp/api/spaces`)).status).toBe(401)
})

test("the app's JSON API writes: block edits, conflicts, roles and versions", async () => {
  const api = async (token: string, method: string, path: string, body?: unknown) => {
    const res = await fetch(`${origin}/mcp/api/${path}`, {
      method,
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: body === undefined ? null : JSON.stringify(body),
    })
    return { status: res.status, json: (await res.json()) as any }
  }
  const token = await signIn(origin)
  const created = await api(token, "POST", "spaces/personal/pages", {
    path: "drafts/app-edit",
    title: "App edit",
    markdown: "# App edit\n\nFirst.\n\nSecond.",
  })
  expect(created.status).toBe(201)
  const [heading, first, second] = created.json.blocks
  expect(heading.text).toBe("# App edit")

  // An edit based on the text the app saw lands, keeping the block's ID.
  const edited = await api(token, "PATCH", `spaces/personal/pages/${created.json.id}`, {
    edits: [
      { op: "replace", block: first.id, text: "First, edited.", expect: "First." },
      { op: "insert", after: first.id, text: "Inserted." },
    ],
  })
  expect(edited.status).toBe(200)
  expect(edited.json.blocks.map((b: { text: string }) => b.text)).toEqual([
    "# App edit",
    "First, edited.",
    "Inserted.",
    "Second.",
  ])
  expect(edited.json.blocks[1].id).toBe(first.id)

  // An insert sent again with the ID the app made for it lands once, on
  // simple and rich pages, and nothing else in its batch is lost.
  for (const format of ["simple", "rich"]) {
    const page = await api(token, "POST", "spaces/personal/pages", {
      path: `drafts/twice-${format}`,
      title: "Twice",
      markdown: "One.",
      format,
    })
    const [one] = page.json.blocks
    const send = (id: string, more: Array<unknown> = []) =>
      api(token, "PATCH", `spaces/personal/pages/${page.json.id}`, {
        edits: [{ op: "insert", after: one.id, id, text: "Two.\n\nThree." }, ...more],
      })
    const sent = await send("abcdefghij01")
    expect(sent.json.blocks[1].id).toBe("abcdefghij01")
    const again = await send("abcdefghij01", [
      { op: "insert", after: "abcdefghij01", id: "abcdefghij02", text: "Between." },
    ])
    expect(again.json.blocks.map((b: { text: string }) => b.text)).toEqual([
      "One.",
      "Two.",
      "Between.",
      "Three.",
    ])
    expect((await send("short")).status).toBe(400)
  }

  // Someone else (an agent over MCP) changes a block; the app's stale edit
  // and stale delete are refused, and nothing in the batch is applied.
  await myles.call("update_page", {
    space: "personal",
    page: created.json.id,
    edits: [{ op: "replace", block: second.id, text: "Second, by an agent." }],
  })
  const stale = await api(token, "PATCH", `spaces/personal/pages/${created.json.id}`, {
    edits: [
      { op: "replace", block: first.id, text: "Lost?", expect: "First, edited." },
      { op: "replace", block: second.id, text: "Overwrite", expect: "Second." },
    ],
  })
  expect(stale.status).toBe(409)
  expect(stale.json.error).toContain(`block "${second.id}" changed`)
  const gone = await api(token, "PATCH", `spaces/personal/pages/${created.json.id}`, {
    edits: [{ op: "delete", block: "zzzz", expect: "x" }],
  })
  expect(gone.status).toBe(409)
  const after = await api(token, "GET", `spaces/personal/pages/${created.json.id}`)
  expect(after.json.markdown).toBe(
    "# App edit\n\nFirst, edited.\n\nInserted.\n\nSecond, by an agent.",
  )

  // A `path` moves the page, and the pages under it, into a topic. Its ID
  // and blocks stay, and edits in the same request land after the move.
  await api(token, "POST", "spaces/personal/pages", {
    path: "drafts/app-edit/aside",
    title: "Aside",
  })
  await api(token, "POST", "spaces/personal/pages", { path: "ideas", title: "Ideas" })
  const moved = await api(token, "PATCH", "spaces/personal/pages/drafts%2Fapp-edit", {
    path: "ideas/app-edit",
    title: "App edit, moved",
  })
  expect(moved.status).toBe(200)
  expect(moved.json).toMatchObject({ id: created.json.id, path: "ideas/app-edit" })
  expect(moved.json.title).toBe("App edit, moved")
  expect(moved.json.blocks[1].id).toBe(first.id)
  const paths = (await api(token, "GET", "spaces/personal/pages")).json.pages.map(
    (p: { path: string }) => p.path,
  )
  expect(paths).toContain("ideas/app-edit/aside")
  expect(paths.filter((p: string) => p.startsWith("drafts/app-edit"))).toEqual([])
  expect((await api(token, "GET", "spaces/personal/pages/drafts%2Fapp-edit")).status).toBe(404)
  // Not under one of its own pages, nor onto a page that's there already.
  const inside = await api(token, "PATCH", `spaces/personal/pages/${created.json.id}`, {
    path: "ideas/app-edit/aside/more",
  })
  expect(inside).toMatchObject({
    status: 400,
    json: { error: expect.stringContaining("inside itself") },
  })
  const clash = await api(token, "PATCH", "spaces/personal/pages/ideas%2Fapp-edit%2Faside", {
    path: "ideas",
  })
  expect(clash).toMatchObject({
    status: 400,
    json: { error: expect.stringContaining("already exists") },
  })

  // A viewer can read a Team Space but not write to it.
  const team = (await api(token, "GET", "spaces")).json.find(
    (s: { kind: string }) => s.kind === "team",
  )
  await myles.call("add_member", { space: team.id, email: "sam@example.com", role: "viewer" })
  const samToken = await signIn(origin, "sam@example.com")
  const plan = await api(samToken, "GET", `spaces/${team.id}/pages/plan`)
  expect(plan.status).toBe(200)
  // Build 8 resends a refused page addition to the personal inbox on
  // 400/403/404. A destination conflict leaves it queued on the phone.
  const queued = { id: "teamonly1234", space: team.id, page: plan.json.id, text: "Check keys" }
  expect((await api(samToken, "POST", "todos", queued)).status).toBe(409)
  const removed = { ...queued, space: "sp_unavailable" }
  expect((await api(samToken, "POST", "todos", removed)).status).toBe(409)
  const modern = await signIn(origin, "sam@example.com", undefined, true)
  expect((await api(modern, "POST", "todos", queued)).status).toBe(403)
  expect((await api(modern, "POST", "todos", removed)).status).toBe(404)
  const refused = await api(samToken, "PATCH", `spaces/${team.id}/pages/plan`, {
    edits: [{ op: "insert", after: null, text: "Sam was here." }],
  })
  expect(refused.status).toBe(403)
  const move = await api(samToken, "PATCH", `spaces/${team.id}/pages/plan`, { path: "elsewhere" })
  expect(move.status).toBe(403)

  // Images: an upload URL, the upload, then the attachment and its download
  // URL. A viewer can read attachments but not add them.
  const upload = await api(token, "POST", `spaces/${team.id}/attachments`, {
    filename: "dot.png",
    contentType: "image/png",
    page: "plan",
  })
  expect(upload.status).toBe(201)
  expect(upload.json.id).toMatch(/^at_[a-z0-9]{8}$/)
  const bytes = Buffer.from("not really a png")
  expect((await fetch(upload.json.uploadUrl, { method: "PUT", body: bytes })).status).toBe(201)
  const att = await api(samToken, "GET", `spaces/${team.id}/attachments/${upload.json.id}`)
  expect(att.json).toMatchObject({ filename: "dot.png", contentType: "image/png", size: 16 })
  expect(att.json.bytes).toBeUndefined()
  const download = await fetch(att.json.downloadUrl)
  expect(Buffer.from(await download.arrayBuffer()).toString()).toBe("not really a png")
  expect(
    (
      await api(samToken, "POST", `spaces/${team.id}/attachments`, {
        filename: "x.png",
        contentType: "image/png",
      })
    ).status,
  ).toBe(403)
  expect((await api(token, "GET", `spaces/${team.id}/attachments/at_nope0000`)).status).toBe(404)

  expect(
    (await api(token, "PATCH", `spaces/personal/pages/${created.json.id}`, { edits: "no" })).status,
  ).toBe(400)
  expect(
    (await api(token, "POST", "spaces/personal/pages", { path: "ideas/app-edit", title: "Again" }))
      .status,
  ).toBe(400)

  const version = await api(token, "POST", "spaces/personal/versions", { message: "From the app" })
  expect(version.status).toBe(200)
  expect(version.json.commit).toMatch(/^[0-9a-f]{40}$/)
})

test("rich pages: JSON blocks with revs, derived Markdown in git, and converting", async () => {
  const api = async (method: string, path: string, body?: unknown) => {
    const res = await fetch(`${origin}/mcp/api/${path}`, {
      method,
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: body === undefined ? null : JSON.stringify(body),
    })
    return { status: res.status, json: (await res.json()) as any }
  }
  const token = await signIn(origin)
  const created = await api("POST", "spaces/personal/pages", {
    path: "rich/demo",
    title: "Rich demo",
    format: "rich",
    markdown: "# Rich demo\n\nFirst **bold**.\n\n- a\n- b",
  })
  expect(created.status).toBe(201)
  expect(created.json.format).toBe("rich")
  const [, first] = created.json.blocks
  expect(created.json.blocks.map((b: any) => b.type)).toEqual([
    "heading",
    "paragraph",
    "bullet",
    "bullet",
  ])
  expect(first).toMatchObject({
    rev: 1,
    text: "First bold.",
    marks: [{ from: 6, to: 10, type: "bold" }],
  })

  // A block as JSON keeps underline and colour; its rev goes up.
  const page = `spaces/personal/pages/${created.json.id}`
  const value = {
    type: "paragraph",
    text: "First, underlined and red.",
    marks: [
      { from: 7, to: 17, type: "underline" },
      { from: 22, to: 25, type: "color", color: "#e05252" },
    ],
  }
  const edited = await api("PATCH", page, {
    edits: [{ op: "replace", block: first.id, value, rev: 1 }],
  })
  expect(edited.status).toBe(200)
  expect(edited.json.blocks[1]).toMatchObject({ id: first.id, rev: 2, marks: value.marks })
  expect(edited.json.markdown).toBe("# Rich demo\n\nFirst, underlined and red.\n\n- a\n- b")

  // An edit based on rev 1 is now stale.
  const stale = await api("PATCH", page, {
    edits: [{ op: "replace", block: first.id, text: "Overwrite", rev: 1 }],
  })
  expect(stale.status).toBe(409)

  // Saving a version commits the .json and its derived .md together.
  await api("POST", "spaces/personal/versions", { message: "Rich demo" })
  const repo = await clone((await api("GET", "spaces")).json[0].id)
  expect(repo.log()[0]!.files.sort()).toEqual(["pages/rich/demo.json", "pages/rich/demo.md"])
  expect(await repo.file("pages/rich/demo.json")).toContain(`"type":"underline"`)
  expect(await repo.file("pages/rich/demo.md")).toContain("format: rich")

  // Converting to simple refuses to lose formatting, then goes with force.
  const refused = await api("PATCH", page, { format: "simple" })
  expect(refused.status).toBe(400)
  expect(refused.json.error).toContain("underline")
  expect((await api("PATCH", page, { format: "simple", force: true })).status).toBe(200)
  const simple = await api("GET", page)
  expect(simple.json.format).toBe("simple")
  expect(simple.json.markdown).toBe("# Rich demo\n\nFirst, underlined and red.\n\n- a\n- b")
  await api("POST", "spaces/personal/versions", {})
  const personal = (await api("GET", "spaces")).json[0].id
  const toSimple = await clone(personal)
  // The .json goes; the .md is the page now, without the derived marker.
  expect(toSimple.log()[0]!.files.sort()).toEqual(["pages/rich/demo.json", "pages/rich/demo.md"])
  expect(await toSimple.file("pages/rich/demo.json").catch(() => "gone")).toBe("gone")
  expect(await toSimple.file("pages/rich/demo.md")).not.toContain("format: rich")

  // And back to rich: each list item becomes its own block, the first keeping its ID.
  expect((await api("PATCH", page, { format: "rich" })).status).toBe(200)
  const back = await api("GET", page)
  expect(back.json.blocks.map((b: any) => b.text)).toEqual([
    "Rich demo",
    "First, underlined and red.",
    "a",
    "b",
  ])
  expect(back.json.blocks[1].id).toBe(first.id)
  await api("POST", "spaces/personal/versions", {})
  const toRich = await clone(personal)
  expect(toRich.log()[0]!.files.sort()).toEqual(["pages/rich/demo.json", "pages/rich/demo.md"])
  expect(await toRich.file("pages/rich/demo.md")).toContain("format: rich")

  // A GFM table becomes a table block; moving it changes the order, not its rev.
  const added = await api("PATCH", page, {
    edits: [{ op: "insert", after: null, text: "| A | B |\n| --- | --: |\n| 1 | 2 |" }],
  })
  const table = added.json.blocks[0]
  expect(table).toMatchObject({
    type: "table",
    rev: 1,
    align: [null, "right"],
    rows: [
      [{ text: "A" }, { text: "B" }],
      [{ text: "1" }, { text: "2" }],
    ],
  })
  const last = added.json.blocks.at(-1).id
  const moved = await api("PATCH", page, { edits: [{ op: "move", block: table.id, after: last }] })
  expect(moved.json.blocks.map((b: any) => b.type)).toEqual([
    "heading",
    "paragraph",
    "bullet",
    "bullet",
    "table",
  ])
  expect(moved.json.blocks.at(-1)).toMatchObject({ id: table.id, rev: 1 })
  expect(moved.json.markdown).toEndWith("- b\n\n| A | B |\n| --- | --: |\n| 1 | 2 |")
})

test("an edit stands when the commit it triggers can't push", async () => {
  const big = (n: number) =>
    Array.from({ length: 30 }, (_, i) => `Paragraph ${n}.${i} ${"lorem ipsum ".repeat(8)}`).join(
      "\n\n",
    )
  const space = (await sam.call("list_spaces")).json[0].id
  const created = (
    await sam.call("create_page", { space, path: "pushes", title: "Pushes", markdown: big(1) })
  ).json
  expect(created.committed).toMatch(/^[0-9a-f]{40}$/)

  await breakPushes(space)
  const edited = (await sam.call("update_page", { space, page: "pushes", markdown: big(2) })).json
  expect(edited.committed).toBeNull()
  expect((await sam.call("read_page", { space, page: "pushes" })).json.markdown).toContain(
    "Paragraph 2.29",
  )
})

test("a second author's edit stands when the first author's version can't push", async () => {
  const space = (await myles.call("create_team_space", { name: "Offline team" })).json.id
  await myles.call("add_member", { space, email: "sam@example.com", role: "editor" })
  await myles.call("create_page", { space, path: "plan", title: "Plan", markdown: "One." })
  await myles.call("save_version", { space })
  const { restore } = await breakPushes(space)

  await myles.call("update_page", { space, page: "plan", markdown: "Two, by Myles." })
  await sam.call("update_page", { space, page: "plan", markdown: "Three, by Sam." })
  expect((await myles.call("read_page", { space, page: "plan" })).json.markdown).toBe(
    "Three, by Sam.",
  )

  // Once pushes work again, each author's version lands as they left it.
  await restore()
  await sam.call("save_version", { space })
  const repo = await clone(space)
  expect(repo.log().map((c) => [c.email, c.trigger])).toEqual([
    ["sam@example.com", "explicit"],
    ["myles@example.com", "handoff"],
  ])
  expect(await repo.file("pages/plan.md")).toContain("Three, by Sam.")
  expect(await repo.file("pages/plan.md", "HEAD~1")).toContain("Two, by Myles.")
})

test("to-dos: added once, listed by Space and page, ticked on their page", async () => {
  const token = await signIn(origin)
  const todos = async (method: string, body?: unknown, query = "") => {
    const res = await fetch(`${origin}/mcp/api/todos${query}`, {
      method,
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: body === undefined ? null : JSON.stringify(body),
    })
    return { status: res.status, json: (await res.json()) as any }
  }
  const listed = async (query = "") =>
    (await todos("GET", undefined, query)).json.map((g: any) => [
      g.space.kind,
      g.pages.map((p: any) => [p.path, p.title, p.todos.map((t: any) => t.text)]),
    ])
  expect(await listed()).toEqual([])

  // Without a page or topic it goes to the To-dos page. A phone that never
  // heard back sends it again, here twice at once, and it's added once.
  const passport = { text: " Renew\npassport ", id: "abcdefgh1234" }
  const sent = await Promise.all([todos("POST", passport), todos("POST", passport)])
  expect(sent.map((r) => r.status).sort()).toEqual([200, 201])
  expect(sent.map((r) => r.json.todo)).toEqual(["abcdefgh1234", "abcdefgh1234"])

  // A new topic makes its page; the same topic again uses it. Topics whose
  // names give one path stay apart.
  const topic = (await todos("POST", { text: "Plan term 1", topic: "AI & Stratégy" })).json
  expect(topic.page).toMatchObject({ path: "ai-strategy", title: "AI & Stratégy" })
  await myles.call("add_todo", { text: "Book room", topic: "ai & stratégy" })
  const other = (await todos("POST", { text: "Other", topic: "AI strategy" })).json
  expect(other.page.path).toBe("ai-strategy-2")

  // A simple page in a Team Space, as agents make them.
  const team = (await myles.call("list_spaces")).json.find((s: any) => s.kind === "team").id
  await myles.call("create_page", {
    space: team,
    path: "plan/release",
    title: "Release",
    markdown: "- [ ] same\n- [ ] same\n- [x] done",
  })
  await todos("POST", { text: "Check the build", space: team, page: "plan/release" })
  expect(await listed()).toEqual([
    [
      "personal",
      [
        ["ai-strategy", "AI & Stratégy", ["Plan term 1", "Book room"]],
        ["ai-strategy-2", "AI strategy", ["Other"]],
        ["to-dos", "To-dos", ["Renew passport"]],
      ],
    ],
    ["team", [["plan/release", "Release", ["same", "same", "Check the build"]]]],
  ])

  // Ticking takes it off the list and changes the page.
  const release = (await myles.call("list_todos", { space: team })).json[0].pages[0]
  const second = { space: team, page: release.id, todo: release.todos[1].id }
  await myles.call("set_todo", { ...second, expect: "same" })
  expect((await myles.call("read_page", { space: team, page: release.id })).json.markdown).toBe(
    "- [ ] same\n- [x] same\n- [x] done\n\n- [ ] Check the build",
  )
  const tick = { space: "personal", page: "to-dos", todo: "abcdefgh1234", checked: true }
  expect((await todos("PATCH", { ...tick, expect: "Renew passport" })).status).toBe(200)
  const inbox = (await myles.call("read_page", { space: "personal", page: "to-dos" })).json
  expect(inbox).toMatchObject({ format: "rich", markdown: "- [x] Renew passport" })
  expect(inbox.blocks).toEqual([
    { id: "abcdefgh1234", rev: 2, type: "todo", checked: true, text: "Renew passport" },
  ])
  // A late retry of the add doesn't bring it back.
  expect((await todos("POST", passport)).json.added).toBe(false)
  expect((await listed())[0][1]).toHaveLength(2)
  expect((await listed("?done=1"))[0][1]).toHaveLength(3)

  // Rewording and deleting one. The page lists its to-dos as the list does.
  const doomed = { text: "Buy mlk", id: "mmmmmmmm1234" }
  await todos("POST", doomed)
  const milk = { space: "personal", page: "to-dos", todo: doomed.id }
  const reworded = { ...milk, checked: false, expect: "Buy mlk", text: " Buy\nmilk " }
  expect((await todos("PATCH", reworded)).status).toBe(200)
  expect((await todos("PATCH", reworded)).status).toBe(409)
  expect((await todos("PATCH", { ...reworded, expect: "Buy milk", text: " " })).status).toBe(400)
  const read = async () => {
    const res = await fetch(`${origin}/mcp/api/spaces/personal/pages/to-dos`, {
      headers: { authorization: `Bearer ${token}` },
    })
    return ((await res.json()) as any).todos.map((t: any) => [t.id, t.text, t.checked])
  }
  const renewed = ["abcdefgh1234", "Renew passport", true]
  expect(await read()).toEqual([renewed, [doomed.id, "Buy milk", false]])
  const remove = async (body: object) => (await todos("POST", body, "/delete")).status
  expect(await remove({ ...milk, expect: "Buy mlk" })).toBe(409)
  expect(await remove({ ...milk, expect: "Buy milk" })).toBe(200)
  expect(await remove({ ...milk, expect: "Buy milk" })).toBe(409)
  expect(await read()).toEqual([renewed])

  // Refusals: a stale tick, someone else's Space, a viewer, bad input.
  expect((await todos("PATCH", { ...tick, checked: false, expect: "Old text" })).status).toBe(409)
  expect(
    (await todos("PATCH", { ...second, checked: true, todo: "nope", expect: "x" })).status,
  ).toBe(409)
  const sams = (await sam.call("list_spaces")).json.find((s: any) => s.kind === "personal").id
  expect((await todos("POST", { text: "x", space: sams })).status).toBe(404)
  expect((await todos("POST", { text: "x", page: "nope" })).status).toBe(404)
  expect((await todos("POST", { text: "x", page: "to-dos", topic: "To-dos" })).status).toBe(400)
  expect((await todos("POST", { text: " \n" })).status).toBe(400)
  await myles.call("add_member", { space: team, email: "sam@example.com", role: "viewer" })
  expect(
    await sam.call("add_todo", { space: team, text: "x" }).catch((e: Error) => e.message),
  ).toContain("viewer")

  // Archiving a page takes its to-dos off the list, and it takes no more.
  await myles.call("archive_page", { space: "personal", page: "ai-strategy-2" })
  expect((await listed())[0][1]).toHaveLength(1)
  const archived = await todos("POST", { text: "x", page: other.page.id })
  expect(archived.status).toBe(400)
  expect(archived.json.error).toContain("archived")

  await myles.call("save_version", { space: "personal" })
  const repo = await clone((await myles.call("list_spaces")).json[0].id)
  expect(await repo.file("pages/to-dos.json")).toContain('"checked":true')
  expect(await repo.file("pages/to-dos.md")).toContain("- [x] Renew passport")
})

test("topics: rename moves them with their pages; archive and restore take their pages", async () => {
  const token = await signIn(origin)
  const api = async (method: string, path: string, body?: unknown) => {
    const res = await fetch(`${origin}/mcp/api/spaces/personal/${path}`, {
      method,
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: body === undefined ? null : JSON.stringify(body),
    })
    return { status: res.status, json: (await res.json()) as any }
  }
  const make = async (path: string, title: string, markdown: string, format = "rich") =>
    (await api("POST", "pages", { path, title, markdown, format })).json
  const topic = await make("camp", "Camp", "# Camp\n\n- [ ] Book the bus")
  const sub = await make("camp/menu", "Menu", "# Menu\n\n- [ ] Order bread", "simple")
  // Archived on its own before: it stays archived when the topic comes back.
  const old = await make("camp/old", "Old", "- [ ] Old job")
  await myles.call("archive_page", { space: "personal", page: old.id })
  await make("camping", "Camping", "")
  const paths = async () =>
    (await api("GET", "pages")).json.pages
      .map((p: any) => p.path)
      .filter((p: string) => p.startsWith("camp"))
  const todos = async () =>
    ((await myles.call("list_todos", { space: "personal" })).json[0]?.pages ?? [])
      .flatMap((p: any) => p.todos.map((t: any) => t.text))
      .filter((t: string) => ["Book the bus", "Order bread", "Old job"].includes(t))

  // Renaming to a name that's taken is refused; the app picks a free one.
  const taken = await api("PATCH", `pages/${topic.id}`, { path: "camping", title: "Camping" })
  expect(taken).toMatchObject({
    status: 400,
    json: { error: expect.stringContaining("already exists") },
  })
  const renamed = await api("PATCH", `pages/${topic.id}`, {
    path: "year-9-camp",
    title: "Year 9 camp",
  })
  expect(renamed.json).toMatchObject({ id: topic.id, path: "year-9-camp", title: "Year 9 camp" })
  // Its heading follows the title, and its subpage moved with it.
  expect(renamed.json.blocks[0]).toMatchObject({ type: "heading", text: "Year 9 camp", rev: 2 })
  expect((await api("GET", `pages/${sub.id}`)).json.path).toBe("year-9-camp/menu")
  expect(await paths()).toEqual(["camping"])

  // Archiving the topic takes its subpage and their to-dos off the lists.
  await myles.call("archive_page", { space: "personal", page: topic.id })
  expect((await api("GET", `pages/${sub.id}`)).json.archived).toBe(true)
  expect(await todos()).toEqual([])
  // A new topic of the same name, archived too, gets a free archive path.
  const again = await make("year-9-camp", "Year 9 camp", "")
  await myles.call("archive_page", { space: "personal", page: again.id })
  expect((await api("GET", `pages/${again.id}`)).json).toMatchObject({
    archived: true,
    path: "year-9-camp-2",
  })

  // The app lists archived pages when asked, and restores over its API too.
  const all = (await api("GET", "pages?archived=1")).json.pages
  expect(all.find((p: any) => p.id === topic.id)).toMatchObject({
    archived: true,
    updatedBy: "myles",
  })
  expect((await api("GET", "pages")).json.pages.some((p: any) => p.archived)).toBe(false)
  // Restoring brings back the topic and its subpage, not the page archived before.
  expect((await api("PATCH", `pages/${topic.id}`, { archived: false })).json.archived).toBe(false)
  expect((await api("GET", `pages/${sub.id}`)).json).toMatchObject({
    archived: false,
    path: "year-9-camp/menu",
  })
  expect((await api("GET", `pages/${old.id}`)).json.archived).toBe(true)
  expect((await todos()).sort()).toEqual(["Book the bus", "Order bread"])
  // The second one comes back beside it, under its old name with "-2".
  await myles.call("archive_page", { space: "personal", page: again.id, archived: false })
  expect((await api("GET", `pages/${again.id}`)).json).toMatchObject({
    archived: false,
    path: "year-9-camp-2",
  })
})

test("to-dos under to-dos, and their notes, over the API and MCP", async () => {
  const token = await signIn(origin)
  const api = async (method: string, path: string, body?: unknown) => {
    const res = await fetch(`${origin}/mcp/api/${path}`, {
      method,
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: body === undefined ? null : JSON.stringify(body),
    })
    return { status: res.status, json: (await res.json()) as any }
  }
  const make = async (path: string, markdown: string, format = "rich") =>
    (await api("POST", "spaces/personal/pages", { path, title: path, markdown, format })).json
  const read = async (id: string) => (await api("GET", `spaces/personal/pages/${id}`)).json
  const edit = (id: string, edits: Array<object>) =>
    api("PATCH", `spaces/personal/pages/${id}`, { edits })
  const shape = async (id: string) =>
    (await read(id)).todos.map(
      (t: any) =>
        `${t.level}${t.checked ? "x" : " "}${t.text}${t.notes ? `: ${t.notes.text}` : ""}`,
    )

  // A Markdown page becomes rich to take a place or notes, whatever the IDs.
  const pod = await make("podcast", "Intro\n\n- [ ] Plan\n- [ ] Plan\n- [x] Done", "simple")
  const on = { space: "personal", page: pod.id }
  const [, plan] = pod.todos
  const sub = { ...on, text: " Pick  a [host] ", id: "subsubsub123", parent: plan.id }
  const marks = [{ from: 9, to: 15, type: "link", url: "https://a.example" }]
  const added = await api("POST", "todos", {
    ...sub,
    marks,
    parentExpect: "Plan",
    notes: { text: "See https://b.example" },
  })
  expect(added.status).toBe(201)
  expect((await api("POST", "todos", sub)).json.added).toBe(false)
  const now = await read(pod.id)
  expect(now.format).toBe("rich")
  expect(now.todos.map((t: any) => [t.text, t.level])).toEqual([
    ["Plan", 0],
    ["Plan", 0],
    ["Pick a [host]", 1],
    ["Done", 0],
  ])
  const [, parent, child, done] = now.todos
  expect(child).toMatchObject({
    id: sub.id,
    parent: parent.id,
    marks: [{ from: 7, to: 13, type: "link", url: "https://a.example" }],
    notes: { text: "See https://b.example" },
  })
  // Search finds words that are only in notes.
  expect((await api("GET", "search?q=b.example")).json.map((h: any) => h.id)).toEqual([pod.id])

  // Both changed the notes, and both are kept. Ticking over the API ticks what's
  // under it only when asked, as build 8 of the iPhone app doesn't ask.
  const change = { ...on, todo: child.id, expect: child.text }
  await api("PATCH", "todos", { ...change, notes: { text: "Mac" }, expectNotes: child.notes.text })
  await api("PATCH", "todos", {
    ...change,
    notes: { text: "Phone" },
    expectNotes: child.notes.text,
  })
  const tick = { ...on, todo: parent.id, expect: "Plan", checked: true }
  expect((await api("PATCH", "todos", tick)).json.under).toEqual([])
  expect(await shape(pod.id)).toEqual([
    "0 Plan",
    "0xPlan",
    "1 Pick a [host]: Mac\n\nPhone",
    "0xDone",
  ])
  // The finished parent stays in the list for the open one under it.
  const mcp = (await myles.call("list_todos", { space: "personal" })).json[0].pages.find(
    (p: any) => p.id === pod.id,
  )
  expect(mcp.todos.map((t: any) => [t.text, t.checked, t.notes])).toEqual([
    ["Plan", false, undefined],
    ["Plan", true, undefined],
    ["Pick a [host]", false, "Mac\n\nPhone"],
  ])
  expect((await api("PATCH", "todos", { ...tick, under: true })).json.under).toEqual([child.id])

  // Agents write notes as Markdown, move to-dos, and tick what's under one.
  const set = { ...on, todo: child.id, expect: child.text }
  await myles.call("set_todo", { ...set, checked: false })
  await myles.call("set_todo", {
    ...set,
    notes: "Ask [Sam](https://s.example)",
    expect_notes: "Mac\n\nPhone",
  })
  await myles.call("set_todo", { ...set, parent: done.id, parent_expect: "Done" })
  await myles.call("add_todo", { ...on, text: "Deeper", parent: child.id, notes: "**n**" })
  expect(await shape(pod.id)).toEqual([
    "0 Plan",
    "0xPlan",
    "0xDone",
    "1 Pick a [host]: Ask Sam",
    "2 Deeper: n",
  ])
  await myles.call("set_todo", { ...on, todo: done.id, expect: "Done" })
  expect((await shape(pod.id)).slice(2)).toEqual([
    "0xDone",
    "1xPick a [host]: Ask Sam",
    "2xDeeper: n",
  ])

  // Deleting one takes what's under it when asked; else that moves up.
  const gone = { ...on, todo: child.id, expect: child.text }
  // Build 8 sends the title but has never seen the notes. A queued delete
  // must not remove notes added elsewhere, even when the title still matches.
  expect((await api("POST", "todos/delete", gone)).status).toBe(409)
  expect((await api("POST", "todos/delete", { ...gone, expectNotes: "Old" })).status).toBe(409)
  expect(
    (await api("PATCH", "todos", { ...gone, checked: false, text: "Choose a host" })).status,
  ).toBe(200)
  expect((await shape(pod.id)).slice(2)).toEqual([
    "0xDone",
    "1 Choose a host: Ask Sam",
    "2xDeeper: n",
  ])
  const seen = { ...gone, expect: "Choose a host", expectNotes: "Ask Sam" }
  expect((await api("POST", "todos/delete", seen)).status).toBe(200)
  expect((await shape(pod.id)).slice(2)).toEqual(["0xDone", "1xDeeper: n"])
  const tree = { ...on, todo: done.id, expect: "Done", under: true }
  expect((await api("POST", "todos/delete", tree)).status).toBe(409)
  const deeper = (await read(pod.id)).todos.at(-1)
  expect(
    (
      await api("POST", "todos/delete", {
        ...on,
        todo: deeper.id,
        expect: "Deeper",
        expectNotes: "n",
      })
    ).status,
  ).toBe(200)
  expect((await api("POST", "todos", { ...on, text: "Plain", parent: done.id })).status).toBe(201)
  expect((await api("POST", "todos/delete", tree)).status).toBe(200)
  expect(await shape(pod.id)).toEqual(["0 Plan", "0xPlan"])

  // Refusals change nothing.
  const late = await api("POST", "todos", { ...on, text: "x", parent: child.id })
  expect(late.status).toBe(409)
  expect((await api("POST", "todos", { text: "x", parent: parent.id })).status).toBe(400)
  const numbered = await make("numbered", "1. [ ] one\n2. [ ] two")
  const odd = { space: "personal", page: numbered.id, todo: numbered.todos[0].id, expect: "one" }
  expect((await api("PATCH", "todos", { ...odd, notes: { text: "n" } })).status).toBe(400)
  expect((await api("PATCH", "todos", { ...odd, checked: true })).status).toBe(200)

  // An editor that doesn't know about notes, as the Mac app before 0.9.0: it
  // replaces, inserts and deletes whole to-do blocks without them.
  const old = await make("old", "- [ ] one\n\n  n1\n- [ ] two\n\n  n2\n- [ ] three\n\n  n3")
  const [one, two, three] = old.blocks
  const plain = ({ notes: _notes, id: _id, rev: _rev, ...b }: any) => b
  // Mac 0.8.0 can move a task past an unchanged block and reword it in
  // the same save. There is no reliable way to attach its unseen notes.
  const move = await edit(old.id, [
    { op: "delete", block: two.id, rev: 1 },
    { op: "insert", after: three.id, values: [{ ...plain(two), text: "second" }] },
  ])
  expect(move.status).toBe(409)
  expect((await read(old.id)).blocks).toEqual(old.blocks)
  await edit(old.id, [
    { op: "replace", block: one.id, rev: 1, value: { ...plain(one), text: "one!" } },
    { op: "delete", block: two.id, rev: 1 },
    { op: "insert", after: three.id, values: [plain(two)] },
    { op: "replace", block: three.id, rev: 1, value: { type: "paragraph", text: "three" } },
  ])
  expect((await read(old.id)).markdown).toBe(
    "- [ ] one!\n\n  n1\n\nthree\n\nn3\n\n- [ ] two\n\n  n2",
  )
  // One that knows can remove them, and deleting a to-do deletes its notes.
  const after = await read(old.id)
  await edit(old.id, [
    { op: "replace", block: one.id, value: { ...plain(after.blocks[0]), notes: null } },
    { op: "delete", block: after.blocks.at(-1).id },
    { op: "replace", block: three.id, value: { type: "paragraph", text: "three", notes: null } },
  ])
  expect((await read(old.id)).markdown).toBe("- [ ] one!\n\nthree\n\nn3")
  expect((await read(old.id)).blocks[1]).not.toHaveProperty("notes")
  // A level that skips one is fitted.
  await edit(old.id, [
    { op: "insert", after: one.id, values: [{ type: "todo", level: 3, text: "deep" }] },
  ])
  expect(await shape(old.id)).toEqual(["0 one!", "1 deep"])
})
