import { expect, setDefaultTimeout, test } from "bun:test"
import { mcpClient, signIn, startWorker } from "./worker"

// The model is scripted, but the Pi tool, sandbox and Space all run in workerd.
setDefaultTimeout(30_000)
const { origin } = await startWorker({ policy: { maxBytes: 100_000 } })
const token = await signIn(origin, undefined, undefined, true)
const { call } = await mcpClient(origin, token)

let asked = 0
async function run(code: string) {
  const res = await fetch(`${origin}/mcp/api/assistant`, {
    method: "POST",
    headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
    body: JSON.stringify({
      id: `code${String(++asked).padStart(8, "0")}`,
      text: JSON.stringify({ calls: [["code_mode", { code }]], toolResult: true }),
    }),
  })
  const turn = (await res.json()) as { answer: string }
  expect(turn).toMatchObject({ status: "done", changes: [] })
  return turn.answer
}

test("combines real personal reads, even when a Team Space has matching notes", async () => {
  const team = (await call("create_team_space", { name: "Team" })).json.id
  const page = async (space: string, task: string) =>
    (
      await call("create_page", {
        space,
        title: "Camp",
        path: "camp",
        markdown: `Canoes\n\n- [ ] ${task}\n- [x] Ropes`,
      })
    ).json.page.id
  const secret = await page(team, "Tent")
  const personal = await page("personal", "Paddles")
  const result = await run(`async () => {
    const hits = await notes.search("canoes", "${team}")
    const current = await notes.readPage(hits[0].page)
    const open = await notes.listTodos()
    const all = await notes.listTodos(true)
    return {
      hits: hits.map(p => p.page), markdown: current.markdown, open: open.items.map(t => t.text),
      count: all.items.length, team: await notes.readPage("${secret}").then(() => true, () => false)
    }
  }`)
  expect(JSON.parse(result)).toEqual({
    hits: [personal],
    markdown: "Canoes\n\n- [ ] Paddles\n- [x] Ropes",
    open: ["Paddles"],
    count: 2,
    team: false,
  })
})

test("the sandbox has no network, host bindings or write tools", async () => {
  const result = await run(`async () => {
    const allowed = p => p.then(() => true, () => false)
    console.log("not part of the result")
    return {
      network: await allowed(fetch("${origin}/")),
      bindings: Object.keys((await import("cloudflare:workers")).env),
      write: await allowed(notes.addTodo("personal", {text: "Not allowed"})),
      tool: await allowed(notes.add_todo({text: "Not allowed"}))
    }
  }`)
  expect(JSON.parse(result)).toEqual({ network: false, bindings: [], write: false, tool: false })
})

test("caps concurrent reads, total note data and the result independently for each run", async () => {
  const id = (
    await call("create_page", {
      space: "personal",
      title: "Long",
      path: "long",
      markdown: "x".repeat(21_000),
    })
  ).json.page.id
  const reads = await run(`async () => {
    const jobs = Array.from({length: 13}, () => notes.search("missing"))
    return (await Promise.allSettled(jobs)).filter(p => p.status === "fulfilled").length
  }`)
  expect(reads).toBe("12")
  const size = await run(`async () => {
    const p = await notes.readPage("${id}")
    return [p.markdown.length, p.truncated]
  }`)
  expect(JSON.parse(size)).toEqual([20_000, true])
  const exhausted = await run(`async () => {
    for (let i = 0; i < 5; i++) await notes.readPage("${id}")
    return true
  }`)
  expect(exhausted).toContain("Too much note data")
  expect(await run(`async () => "x".repeat(9000)`)).toContain("Result too large")
})
