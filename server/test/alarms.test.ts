import { expect, test } from "bun:test"
import { type AlarmWake, mcpClient, signIn, startWorker } from "./worker"

test("workerd wakes a delegated review and rearms Monday's brief across Sydney's DST change", async () => {
  let fired: PromiseWithResolvers<AlarmWake> | undefined
  const { mf, db, origin } = await startWorker({ onAlarm: (event) => fired?.resolve(event) })
  const token = await signIn(origin, undefined, undefined, true)
  const { call } = await mcpClient(origin, token)
  const api = async (path = "", body?: object) => {
    const response = await fetch(`${origin}/mcp/api/assistant${path}`, {
      method: body ? "POST" : "GET",
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: body ? JSON.stringify(body) : null,
    })
    expect(response.status).toBe(200)
    return (await response.json()) as any
  }
  const weekly = (enabled: boolean) => api("/review", { action: "weekly", enabled })
  const ns = await mf.getDurableObjectNamespace("ASSISTANT")
  const user = await db.prepare("SELECT id FROM users").first<string>("id")
  const assistant = ns.getByName(user!) as unknown as {
    clock(now?: number): Promise<number | null>
  }
  const wake = async (due: number, next: number) => {
    // Ignore Pi's own wakes while setting up the chat.
    fired = Promise.withResolvers<AlarmWake>()
    // Inspect the actual stored deadline and move to just before it. No client
    // reads until workerd has delivered the alarm and Lifecycle has returned.
    expect(await assistant.clock(due - 250)).toBe(due)
    const event = await fired.promise
    fired = undefined
    expect(event.at).toBeGreaterThanOrEqual(due)
    expect(event.next).toBe(next)
  }

  await assistant.clock(Date.parse("2027-03-28T08:00:00+11:00")) // Sunday
  const { json } = await call("add_todo", { topic: "Camp", text: "Pack the tent" })
  const page = json.page.id
  const question = "What should I pack?"
  const queue = async (turnId: string, due: string) => {
    const script = { calls: [["propose_review", { page, question, due }]] }
    await api("", { id: turnId, text: JSON.stringify(script) })
    const { id, revision } = (await api()).cards.find((c: any) => c.turn === turnId)
    const approved = await api("/review", { action: "accept", id, revision })
    expect(approved.cards[0]).toMatchObject({ id, state: "queued" })
    return approved.cards[0]
  }
  const { id } = await queue("ask000000001", "tomorrow at 8am")
  expect((await weekly(true)).brief).toContain("Camp: Pack the tent")
  // Dismissing the earliest job should move the shared alarm back to 8am.
  const earlier = await queue("ask000000002", "tomorrow at 7am")
  expect(await assistant.clock()).toBe(Date.parse("2027-03-29T07:00:00+11:00"))
  await api("/review", { action: "dismiss", id: earlier.id, revision: earlier.revision })
  await call("add_todo", { topic: "Travel", text: "Book train" })

  const monday = Date.parse("2027-03-29T09:00:00+11:00")
  const next = Date.parse("2027-04-05T09:00:00+10:00")
  await wake(Date.parse("2027-03-29T08:00:00+11:00"), monday)
  const { cards, brief } = await api()
  expect(brief).not.toContain("Book train")
  expect(cards).toMatchObject([{ id, state: "ready", source: { id: page } }])
  const input = JSON.parse(cards[0].result)
  expect(JSON.parse(input.messages.at(-1).content)).toEqual({
    question,
    pages: [{ title: "Camp", markdown: expect.stringContaining("Pack the tent") }],
  })

  // Pausing after approval must catch a scheduled run, but not the brief.
  const paused = await queue("ask000000003", "today at 8:30am")
  await db.prepare("UPDATE ai_budget SET limit_cents = 0").run()
  await wake(Date.parse("2027-03-29T08:30:00+11:00"), monday)
  expect((await api()).cards[0]).toMatchObject({
    id: paused.id,
    state: "failed",
    result: expect.stringContaining("paused"),
  })
  await wake(monday, next)
  expect((await api()).brief).toContain("Travel: Book train")
  await call("set_todo", { space: "personal", page, todo: json.todo, expect: "Pack the tent" })
  await wake(next, Date.parse("2027-04-12T09:00:00+10:00"))
  expect((await api()).brief).toContain("Since last brief: 1 ticked, 1 still open")
  expect(await weekly(false)).toMatchObject({ weekly: false, brief: null })
  expect(await assistant.clock()).toBeNull()
}, 30_000)
