import { expect, setDefaultTimeout, test } from "bun:test"
import { mcpClient, signIn, startWorker } from "./worker"

// The assistant end to end, over the app's API: Pi in its Durable Object with
// a scripted model (test/worker.ts), changing real pages.

setDefaultTimeout(30_000)
const { origin } = await startWorker({ policy: { pauseMs: 60_000 } })
const token = await signIn(origin, undefined, undefined, true)
const myles = await mcpClient(origin, token)
const sam = await mcpClient(origin, await signIn(origin, "sam@example.com"))

const api = async (method: string, path = "", body?: unknown, auth = token) => {
  const res = await fetch(`${origin}/mcp/api/assistant${path}`, {
    method,
    headers: { authorization: `Bearer ${auth}`, "content-type": "application/json" },
    body: body === undefined ? null : JSON.stringify(body),
  })
  return { status: res.status, json: (await res.json()) as any }
}
type Script = {
  calls?: Array<[string, object]>
  answer?: string
  fail?: boolean
  wait?: number
  heard?: boolean
  context?: boolean
  toolResult?: boolean
}
let asked = 0
const newId = () => `ask${String(++asked).padStart(9, "0")}`
const ask = async (script: Script, id = newId()) =>
  (await api("POST", "", { id, text: JSON.stringify(script) })).json
const undo = async (turn: { id: string }) => (await api("POST", `/${turn.id}/undo`)).json
const todos = async (space = "personal") =>
  ((await myles.call("list_todos", { space, include_done: true })).json[0]?.pages ?? []).flatMap(
    (p: any) => p.todos.map((t: any) => [p.title, t.text, t.checked]),
  )
const states = (turn: any) => turn.changes.map((c: any) => [c.kind, c.text, c.state])

test("one deployment budget covers simultaneous accounts and retains unknown charges", async () => {
  const other = await startWorker()
  const { db, origin } = other
  const first = await signIn(origin, undefined, undefined, true)
  const second = await signIn(origin, "sam@example.com", undefined, true)
  const send = async (auth: string, script: object) => {
    const res = await fetch(`${origin}/mcp/api/assistant`, {
      method: "POST",
      headers: { authorization: `Bearer ${auth}`, "content-type": "application/json" },
      body: JSON.stringify({ id: newId(), text: JSON.stringify(script) }),
    })
    return (await res.json()) as { status: string; answer: string }
  }
  await db.prepare("DELETE FROM ai_budget").run()
  expect((await send(first, {})).answer).toContain("paused")
  await db.prepare("INSERT INTO ai_budget VALUES (1, 32)").run()
  // A valid tail releases the unused reservation, charging even cached
  // prompt tokens at full price and including the extra reasoning tokens.
  const usage = { prompt_tokens: 200, cached_tokens: 80, completion_tokens: 12, total_tokens: 220 }
  expect((await send(first, { usage })).status).toBe("done")
  expect(await db.prepare("SELECT nanos, settled FROM ai_calls").first()).toEqual({
    nanos: 84000,
    settled: 1,
  })
  const race = await Promise.all([send(first, { wait: 30 }), send(second, { wait: 30 })])
  expect(race.map((r) => r.status).sort()).toEqual(["done", "failed"])
  expect((await send(second, {})).answer).toContain("spending limit")
  expect(await db.prepare("SELECT sum(nanos) AS used FROM ai_calls").first()).toEqual({
    used: 319572000,
  })
})

test("adds to-dos once under its own name, and undoes the request", async () => {
  await myles.call("add_todo", { text: "Mine" })
  const script: Script = {
    calls: [
      ["add_todo", { text: "Ring the bus company by Thursday", new_topic: "Year 9 camp" }],
      ["add_todo", { text: "Buy sunscreen" }],
    ],
    answer: "Added both.",
  }
  const id = newId()
  const turn = await ask(script, id)
  expect(turn).toMatchObject({ id, status: "done", answer: "Added both." })
  const both = [
    ["Year 9 camp", "Ring the bus company by Thursday", false],
    ["To-dos", "Buy sunscreen", false],
  ]
  expect((await todos()).sort()).toEqual([["To-dos", "Mine", false], ...both].sort())
  // A phone that never heard back sends it again.
  expect(await ask(script, id)).toEqual(turn)
  expect(await todos()).toHaveLength(3)

  await myles.call("save_version", { space: "personal" })
  const history = (await myles.call("page_history", { space: "personal", page: "to-dos" })).json
  expect(history.commits.map((c: any) => c.author)).toEqual([expect.not.stringMatching(/^Assis/)])
  expect(history.pendingChanges.map((c: any) => c.author)).toEqual([
    expect.stringMatching(/^Assistant for /),
  ])

  expect(states(await undo(turn))).toEqual([
    ["todo", "Ring the bus company by Thursday", "undone"],
    ["todo", "Buy sunscreen", "undone"],
  ])
  expect(await todos()).toEqual([["To-dos", "Mine", false]])
  // The topic it made goes too, and can be made and undone again.
  const paths = async () =>
    (await myles.call("list_pages", { space: "personal" })).json.pages.map((p: any) => p.path)
  expect(await paths()).toEqual(["to-dos"])
  await undo(await ask(script))
  expect(await paths()).toEqual(["to-dos"])
})

test("undo keeps what has been changed since", async () => {
  const turn = await ask({
    calls: [
      ["add_todo", { text: "Ticked since" }],
      ["add_todo", { text: "Left alone" }],
      ["create_page", { title: "Camp ideas", body: "Canoes." }],
    ],
  })
  const [inbox] = (await myles.call("list_todos", { space: "personal" })).json[0].pages
  const todo = inbox.todos.find((t: any) => t.text === "Ticked since")
  await myles.call("set_todo", {
    space: "personal",
    page: inbox.id,
    todo: todo.id,
    expect: todo.text,
  })
  const page = (await myles.call("read_page", { space: "personal", page: "camp-ideas" })).json
  await myles.call("update_page", {
    space: "personal",
    page: page.id,
    edits: [{ op: "insert", after: page.blocks.at(-1).id, text: "And kayaks." }],
  })
  expect(states(await undo(turn))).toEqual([
    ["todo", "Ticked since", "kept"],
    ["todo", "Left alone", "undone"],
    ["page", "Camp ideas", "kept"],
  ])
  // The assistant is told what was undone, once however often it's pressed.
  await undo(turn)
  const heard: string = (await ask({ heard: true })).answer
  expect(heard.split("[From the app]").at(-1)).toEndWith(
    `.
- Not undone, because it has changed since: adding "Ticked since" on To-dos
- Undone: adding "Left alone" on To-dos
- Not undone, because it has changed since: creating the page "Camp ideas"`,
  )
  expect(heard.split('adding "Left alone"')).toHaveLength(2)
  expect((await todos()).map((t: any) => t[1])).toEqual(["Mine", "Ticked since"])
  expect(
    (await myles.call("read_page", { space: "personal", page: "camp-ideas" })).json.markdown,
  ).toBe("# Camp ideas\n\nCanoes.\n\nAnd kayaks.")
})

test("ticks a to-do on a Markdown page, and unticks it on undo", async () => {
  await myles.call("create_page", {
    space: "personal",
    path: "shed",
    title: "Shed",
    markdown: "- [ ] Oil the mower\n- [x] Sweep",
  })
  const shed = (
    await myles.call("list_todos", { space: "personal", include_done: true })
  ).json[0].pages.find((p: any) => p.title === "Shed")
  const tick = (n: number, ticked: boolean): [string, object] => [
    "set_todo",
    { page: shed.id, todo: shed.todos[n].id, text: shed.todos[n].text, ticked },
  ]
  // Sweep is ticked already, so that's no change to undo.
  const turn = await ask({ calls: [tick(0, true), tick(1, true)] })
  expect(states(turn)).toEqual([["tick", "Oil the mower", "made"]])
  const markdown = async () =>
    (await myles.call("read_page", { space: "personal", page: "shed" })).json.markdown
  expect(await markdown()).toBe("- [x] Oil the mower\n- [x] Sweep")
  await undo(turn)
  expect(await markdown()).toBe("- [ ] Oil the mower\n- [x] Sweep")
})

test("undo takes back sub-to-dos, notes and ticks under a to-do, but not what's changed since", async () => {
  // A Markdown page, which the first notes make rich.
  const made = await myles.call("create_page", {
    space: "personal",
    path: "fair",
    title: "Fair",
    markdown: "- [ ] Stall\n   - [ ] Table\n   - [ ] Sign\n\n     Blue.\n   - [x] Float",
  })
  const page = made.json.page.id
  const list = async () =>
    (await myles.call("list_todos", { space: "personal", include_done: true })).json[0].pages.find(
      (p: any) => p.id === page,
    ).todos
  const shape = async () =>
    (await list()).map(
      (t: any) => `${t.level}${t.checked ? "x" : " "}${t.text}${t.notes ? `: ${t.notes}` : ""}`,
    )
  const before = await shape()
  const arg = async (text: string) => {
    const todo = (await list()).find((t: any) => t.text === text)
    return { page, todo: todo.id, text }
  }
  const notes = await ask({
    calls: [
      ["set_todo", { ...(await arg("Table")), ticked: true }],
      ["add_to_notes", { ...(await arg("Sign")), notes: "From [Bo](https://b.example)" }],
    ],
  })
  expect(states(notes)).toEqual([
    ["tick", "Table", "made"],
    ["notes", "Sign", "made"],
  ])
  expect(await shape()).toEqual([
    "0 Stall",
    "1xTable",
    "1 Sign: Blue.\n\nFrom [Bo](https://b.example)",
    "1xFloat",
  ])
  await undo(notes)
  expect(await shape()).toEqual(before)

  const stall = await arg("Stall")
  const more = await ask({
    calls: [
      [
        "add_todo",
        { text: "Cash tin", page, under: stall.todo, under_text: "Stall", notes: "$50" },
      ],
      ["set_todo", { ...stall, ticked: true }],
    ],
  })
  expect(states(more)).toEqual([
    ["todo", "Cash tin", "made"],
    ["tick", "Stall", "made"],
    ["tick", "Table", "made"],
    ["tick", "Sign", "made"],
    ["tick", "Cash tin", "made"],
  ])
  expect((await shape()).every((t: string) => t[1] === "x")).toBe(true)
  await undo(more)
  expect(await shape()).toEqual(before)

  // Notes added to since stay, and so does a to-do that has one under it since.
  const kept = await ask({
    calls: [
      ["add_to_notes", { ...(await arg("Sign")), notes: "Big" }],
      ["add_todo", { text: "Prizes", page }],
    ],
  })
  const set = async (text: string, change: object) => {
    const { todo } = await arg(text)
    await myles.call("set_todo", { space: "personal", page, todo, expect: text, ...change })
  }
  await set("Sign", { notes: "Mine" })
  const prizes = await arg("Prizes")
  await myles.call("add_todo", { space: "personal", page, text: "Teddy", parent: prizes.todo })
  expect(states(await undo(kept))).toEqual([
    ["notes", "Sign", "kept"],
    ["todo", "Prizes", "kept"],
  ])
  expect(await shape()).toEqual([
    "0 Stall",
    "1 Table",
    "1 Sign: Blue.\n\nBig\n\nMine",
    "1xFloat",
    "0 Prizes",
    "1 Teddy",
  ])
})

test("links and undo follow pages moved since", async () => {
  const turn = await ask({
    calls: [
      ["add_todo", { text: "Book the hall", new_topic: "Fete" }],
      ["create_page", { title: "Fete stalls", body: "Cakes." }],
    ],
  })
  // Myles drags both into a topic of his own in the app.
  await myles.call("create_page", {
    space: "personal",
    path: "school",
    title: "School",
    markdown: "",
  })
  for (const page of ["fete", "fete-stalls"]) {
    const res = await fetch(`${origin}/mcp/api/spaces/personal/pages/${page}`, {
      method: "PATCH",
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: JSON.stringify({ path: `school/${page}` }),
    })
    expect(res.status).toBe(200)
  }
  expect(await todos()).toContainEqual(["Fete", "Book the hall", false])
  const stalls = (await myles.call("read_page", { space: "personal", page: "school/fete-stalls" }))
    .json.id
  expect(await ask({ answer: `See [the stalls](notes:${stalls}).` })).toMatchObject({
    answer: "See the stalls.",
    sources: [{ id: stalls, title: "Fete stalls" }],
  })

  expect(states(await undo(turn))).toEqual([
    ["todo", "Book the hall", "undone"],
    ["page", "Fete stalls", "undone"],
  ])
  const pages = (await myles.call("list_pages", { space: "personal" })).json.pages
  expect(pages.map((p: any) => p.path).filter((p: string) => p.startsWith("school"))).toEqual([
    "school",
  ])
})

test("undo leaves topics you've renamed, archived or filled alone", async () => {
  const patch = (page: string, body: object) =>
    fetch(`${origin}/mcp/api/spaces/personal/pages/${page}`, {
      method: "PATCH",
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: JSON.stringify(body),
    })
  const page = async (ref: string) =>
    (await myles.call("read_page", { space: "personal", page: ref })).json
  const turn = await ask({
    calls: [
      ["add_todo", { text: "Hire the urn", new_topic: "Trivia night" }],
      ["add_todo", { text: "Price the cupcakes", new_topic: "Bake sale" }],
      ["create_page", { title: "Stall roster", body: "Sam: 9am." }],
    ],
  })
  // Myles renames one topic with its path, archives another, and files a
  // page under the page the assistant made.
  const trivia = (await page("trivia-night")).id
  expect((await patch(trivia, { path: "quiz-night", title: "Quiz night" })).status).toBe(200)
  await myles.call("archive_page", { space: "personal", page: "bake-sale" })
  const roster = await page("stall-roster")
  await myles.call("create_page", {
    space: "personal",
    path: "stall-roster/week-two",
    title: "Week two",
    markdown: "",
  })

  expect(states(await undo(turn))).toEqual([
    ["todo", "Hire the urn", "undone"],
    ["todo", "Price the cupcakes", "undone"],
    // Archiving it would take Week two too.
    ["page", "Stall roster", "kept"],
  ])
  // The renamed topic stays, now empty; the roster stays with its page under it.
  expect(await page(trivia)).toMatchObject({ path: "quiz-night", archived: false })
  expect((await page(roster.id)).archived).toBe(false)
  expect((await page("stall-roster/week-two")).archived).toBe(false)
  expect(await todos()).not.toContainEqual(expect.arrayContaining(["Hire the urn"]))
})

test("answers link only pages in your own Space, and it can't reach a Team Space", async () => {
  const team = (await myles.call("create_team_space", { name: "Camp team" })).json.id
  const secret = (
    await myles.call("create_page", { space: team, path: "bus", title: "Bus", markdown: "Kiama" })
  ).json.page.id
  const shed = (await myles.call("read_page", { space: "personal", page: "shed" })).json.id
  const turn = await ask({
    calls: [
      ["search_notes", { query: "kiama" }],
      ["read_page", { page: secret }],
      ["add_todo", { text: "Leak", page: secret }],
      ["propose_memory", { page: secret, text: "Kiama" }],
      ["propose_review", { page: secret, question: "Where is the camp?" }],
    ],
    answer: `See [Shed](notes:${shed}), [Bus](notes:${secret}) and [none](notes:pg_none).`,
  })
  expect(turn).toMatchObject({
    answer: "See Shed, Bus and none.",
    sources: [{ id: shed, title: "Shed" }],
    changes: [],
  })
  expect(await todos(team)).toEqual([])
  expect((await api("GET")).json.cards).toEqual([])
})

test("requests are private, and one that fails or takes long says so", async () => {
  const failed = await ask({ fail: true })
  expect(failed).toMatchObject({ status: "failed", changes: [] })
  // A failure doesn't hold up the next one; two at once keep their own changes.
  const [slow, quick] = await Promise.all([
    ask({ wait: 1000, calls: [["add_todo", { text: "Slow" }]] }),
    Bun.sleep(300).then(() => ask({ calls: [["add_todo", { text: "Quick" }]] })),
  ])
  expect([states(slow), states(quick)]).toEqual([
    [["todo", "Slow", "made"]],
    [["todo", "Quick", "made"]],
  ])
  expect((await api("GET", `/${slow.id}`)).json).toEqual(slow)

  const sams = await signIn(origin, "sam@example.com", undefined, true)
  expect((await api("GET", `/${slow.id}`, undefined, sams)).status).toBe(404)
  expect((await api("POST", `/${slow.id}/undo`, undefined, sams)).status).toBe(404)
  expect((await sam.call("list_todos")).json).toEqual([])
  expect((await api("POST", "", { id: "short", text: "x" })).status).toBe(400)
  expect((await api("POST", "", { id: newId(), text: " " })).status).toBe(400)
})

test("personal history follows the account, not a notes-only grant or a request ID", async () => {
  const turn = await ask({ answer: "Private answer" })
  const ordinary = await signIn(origin)
  for (const [method, path] of [
    ["GET", ""],
    ["GET", `/${turn.id}`],
    ["POST", ""],
    ["POST", "/review"],
    ["POST", `/${turn.id}/undo`],
  ] as const) {
    const denied = await api(method, path, undefined, ordinary)
    expect(denied.status).toBe(403)
    expect(denied.json.error).toMatch(/Update .*sign in again/)
  }
  const other = await signIn(origin, "sam@example.com", undefined, true)
  expect((await api("GET", "", undefined, other)).json.turns).toEqual([])
  const second = await signIn(origin, undefined, undefined, true)
  expect((await api("GET", "", undefined, second)).json.turns[0]).toEqual(turn)
  expect((await api("POST", "", { id: turn.id, text: "Different" }, second)).status).toBe(409)
})

test("only current, confirmed memory goes into a fresh Pi context", async () => {
  const edit = (revision: number, text: string) =>
    api("POST", "/review", { action: "memory", revision, text })
  expect((await edit(0, "I take the Manly ferry.")).json).toMatchObject({
    revision: 1,
    memory: "I take the Manly ferry.",
  })
  expect((await ask({ context: true })).answer).toContain("Manly ferry")
  const recall = async () =>
    JSON.parse(
      (await ask({ calls: [["recall_requests", { query: "Manly" }]], toolResult: true })).answer,
    )
  expect(await recall()).toHaveLength(1)
  expect((await edit(0, "Stale")).status).toBe(409)
  const old = await ask({ calls: [["add_todo", { text: "Buy a Manly ticket" }]] })
  expect((await edit(1, "")).json).toMatchObject({ memory: "", revision: 2 })
  expect(states(await undo(old))).toEqual([["todo", "Buy a Manly ticket", "undone"]])
  expect((await ask({ heard: true })).answer).not.toContain("Manly")
  expect(await recall()).toEqual([])
  expect((await ask({ context: true })).answer).not.toContain("Manly ferry")
})

test("Pi proposes, two devices review once and Done ticks the original", async () => {
  const added = await ask({
    calls: [["add_todo", { text: "Book the ferry", new_topic: "Transport" }]],
    toolResult: true,
  })
  const { page, todo } = JSON.parse(added.answer)
  // The model can retry a rejected time with a guessed suffix or omit the time.
  const unclear = await ask({
    answer: "Remind me to book the ferry tomorrow at 7.",
    calls: [
      ["propose_followup", { page, todo, due: "tomorrow at 7" }],
      ["propose_followup", { page, todo, due: "tomorrow at 7pm" }],
      ["propose_followup", { page, todo, due: "tomorrow" }],
    ],
    toolResult: true,
  })
  expect(unclear.answer).toContain("7am or 7pm")
  expect((await api("GET")).json.followups).toEqual([])
  const proposed = await ask({
    calls: [["propose_followup", { page, todo, due: "tomorrow at 10am", draft: "Check seats" }]],
    toolResult: true,
  })
  const item = JSON.parse(proposed.answer)
  expect(item).toMatchObject({
    title: "Book the ferry",
    state: "proposed",
    revision: 1,
    turn: proposed.id,
  })
  const decide = (action: string, revision: number) =>
    api("POST", "/review", { action, revision, id: item.id })
  const needsYou = async () =>
    JSON.parse(
      (await ask({ calls: [["list_followups", { needs_you: true }]], toolResult: true })).answer,
    )
  expect(await needsYou()).toEqual([item])
  expect((await decide("done", 1)).status).toBe(400)
  const results = await Promise.all([decide("save", 1), decide("save", 1)])
  expect(results.map((r) => r.status).sort()).toEqual([200, 409])
  expect((await api("GET")).json.followups).toEqual([{ ...item, state: "scheduled", revision: 2 }])
  expect(await needsYou()).toEqual([])
  // The follow-up doesn't show or authorise completing later sub-tasks.
  await myles.call("add_todo", {
    page,
    parent: todo,
    parent_expect: "Book the ferry",
    text: "Check the weather",
  })
  // The draft is based on the page we just changed. Reconfirm it first.
  expect((await decide("done", 2)).status).toBe(409)
  const [changed] = await needsYou()
  expect(changed.state).toBe("changed")
  const [saved] = (await decide("save", changed.revision)).json.followups
  expect((await decide("done", saved.revision)).json.followups[0].state).toBe("done")
  expect(await todos()).toContainEqual(["Transport", "Book the ferry", true])
  expect(await todos()).toContainEqual(["Transport", "Check the weather", false])
  expect((await decide("cancel", 2)).status).toBe(409)
})

test("the weekly snapshot uses only current personal tasks and can be paused", async () => {
  const weekly = (enabled: boolean) => api("POST", "/review", { action: "weekly", enabled })
  const other = await signIn(origin, "sam@example.com", undefined, true)
  await sam.call("add_todo", { text: "Sam's private task" })
  const added = await myles.call("add_todo", { text: "Ask about launch", topic: "A brief" })
  const { json } = await weekly(true)
  expect(json.weekly).toBe(true)
  expect(json.brief).toContain("A brief: Ask about launch")
  expect(json.brief).not.toContain("Sam's private task")
  await myles.call("set_todo", {
    space: "personal",
    page: added.json.page.id,
    todo: added.json.todo,
    expect: "Ask about launch",
  })
  expect((await weekly(true)).json.brief).toContain("1 ticked")
  expect((await api("GET", "", undefined, other)).json).toMatchObject({
    weekly: false,
    brief: null,
  })
  expect((await weekly(false)).json).toMatchObject({ weekly: false, brief: null })
})

const proposal = async (turn: { id: string; answer: string }) => {
  const card = (await api("GET")).json.cards.find((c: any) => c.turn === turn.id)
  expect(card).toBeDefined()
  const { id, revision, turn: request, ...details } = card
  expect(JSON.parse(turn.answer)).toEqual(details)
  return card
}

test("a memory quote needs its owner's approval and a correction retires its source", async () => {
  const quote = "I travel via Circular Quay."
  const turn = await ask({ calls: [["propose_memory", { text: quote }]], toolResult: true })
  const card = await proposal(turn)
  expect(card).toMatchObject({ state: "proposed", kind: "memory", turn: turn.id, text: quote })
  expect((await ask({ context: true })).answer).not.toContain(quote)
  const accept = { action: "accept", id: card.id, revision: card.revision }
  const other = await signIn(origin, "sam@example.com", undefined, true)
  expect((await api("POST", "/review", accept, other)).status).toBe(409)
  const saved = (await api("POST", "/review", accept)).json
  expect(saved.memory).toContain(quote)
  expect(saved.cards).toContainEqual({ ...card, state: "saved", revision: 2 })
  expect((await api("POST", "/review", accept)).status).toBe(409)
  expect((await ask({ context: true })).answer).toContain(quote)
  const change = { action: "memory", revision: saved.revision, text: "I cycle to work." }
  expect((await api("POST", "/review", change)).json.cards).toEqual([])
  expect((await ask({ context: true })).answer).not.toContain(quote)
})

test("page memory must quote the approved personal source, unchanged", async () => {
  const text = "My bicycle takes 32 mm tyres."
  const added = await myles.call("create_page", {
    space: "personal",
    title: "Bicycle",
    path: "bicycle",
    markdown: text,
  })
  const page = added.json.page.id
  const propose = async (words: string) =>
    ask({ calls: [["propose_memory", { page, text: words }]], toolResult: true })
  expect((await propose("My bicycle takes 25 mm tyres.")).answer).toContain("exact words")
  const first = await proposal(await propose(text))
  const accept = (id: string) => api("POST", "/review", { action: "accept", id, revision: 1 })
  await myles.call("add_todo", { page, text: "Check the size" })
  expect((await accept(first.id)).status).toBe(409)
  expect((await api("GET")).json.memory).not.toContain(text)
  const second = await proposal(await propose(text))
  const saved = (await accept(second.id)).json
  expect(saved.memory).toContain(text)
  expect(saved.cards[0]).toMatchObject({ state: "saved", source: { id: page, title: "Bicycle" } })
  await api("POST", "/review", {
    action: "memory",
    revision: saved.revision,
    text: "I cycle to work.",
  })
})

test("approved reviews run off chat with just the chosen personal page and no tools", async () => {
  const added = await myles.call("add_todo", { text: "Bring two paddles", topic: "Paddle" })
  const page = added.json.page.id
  const question = "What do I need to pack?"
  const propose = async (due?: string) =>
    proposal(await ask({ calls: [["propose_review", { page, question, due }]], toolResult: true }))
  const decide = (card: any, action: string) =>
    api("POST", "/review", { action, id: card.id, revision: card.revision })
  const finished = async (id: string) => {
    for (let i = 0; i < 60; i++) {
      await Bun.sleep(150)
      const card = (await api("GET")).json.cards.find((c: any) => c.id === id)
      if (!["queued", "running"].includes(card.state)) return card
    }
    throw new Error("The background review did not finish")
  }
  const later = await propose("tomorrow at 10am")
  expect(later).toMatchObject({ state: "proposed", source: { id: page, title: "Paddle" } })
  const queued = (await decide(later, "accept")).json.cards[0]
  expect(queued.state).toBe("queued")
  expect((await decide(queued, "dismiss")).json.cards).toEqual([])
  const listed = async () =>
    JSON.parse((await ask({ calls: [["list_reviews", {}]], toolResult: true })).answer)
  expect(await listed()).toEqual([])
  const now = await propose()
  const results = await Promise.all([decide(now, "accept"), decide(now, "accept")])
  expect(results.map((r) => r.status).sort()).toEqual([200, 409])
  const ready = await finished(now.id)
  expect(ready.state).toBe("ready")
  expect(await listed()).toEqual([
    { kind: "review", state: "ready", text: question, source: ready.source, result: ready.result },
  ])
  const input = JSON.parse(ready.result)
  expect(input.tools).toBe(0)
  expect(input.messages.map((m: any) => m.role)).toEqual(["system", "user"])
  expect(ready.result).toContain("Bring two paddles")
  expect(ready.result).not.toContain("cycle to work")
  const old = await propose()
  await myles.call("add_todo", { page, text: "Bring sunscreen" })
  expect((await decide(old, "accept")).status).toBe(200)
  expect((await finished(old.id)).state).toBe("changed")
  const second = (await myles.call("add_todo", { topic: "Picnic", text: "Pack lunch" })).json.page
    .id
  const compare = async (weekly: boolean) =>
    proposal(
      await ask({
        calls: [
          [
            "propose_review",
            {
              page,
              additional: [second],
              question,
              ...(weekly && { due: "tomorrow at 11am", weeks: 3 }),
            },
          ],
        ],
        toolResult: true,
      }),
    )
  const multi = await compare(false)
  expect(multi.additional).toEqual([{ id: second, title: "Picnic" }])
  // A client which only showed one page must not be able to approve two.
  expect((await decide(multi, "accept")).status).toBe(409)
  const agree = (id: string, weeks?: number) =>
    api("POST", "/review", {
      action: "accept",
      id,
      revision: 1,
      pages: [page, second],
      weeks,
    })
  expect((await agree(multi.id)).status).toBe(200)
  const result = await finished(multi.id)
  expect(result).toMatchObject({ source: { id: page }, additional: [{ id: second }] })
  const data = JSON.parse(result.result)
  expect(JSON.parse(data.messages[1].content).pages).toEqual([
    { title: "Paddle", markdown: expect.stringContaining("Bring sunscreen") },
    { title: "Picnic", markdown: expect.stringContaining("Pack lunch") },
  ])
  const series = await compare(true)
  expect((await agree(series.id)).status).toBe(409)
  expect((await agree(series.id, 2)).status).toBe(409)
  const scheduled = (await agree(series.id, 3)).json.cards[0]
  expect(scheduled).toMatchObject({ id: series.id, weeks: 3, state: "queued" })
  expect((await decide(scheduled, "dismiss")).status).toBe(200)
  const other = await signIn(origin, "sam@example.com", undefined, true)
  expect((await api("GET", "", undefined, other)).json.cards).toEqual([])
})
