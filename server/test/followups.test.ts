import type { LifecycleJobs } from "agents/lifecycle"
import { Database } from "bun:sqlite"
import { expect, setSystemTime, test } from "bun:test"
import { Cards } from "../src/cards"
import { FollowUps, nextMonday, parseDue } from "../src/followups"
import type { Operations } from "../src/ops"

const monday = Date.parse("2027-01-03T23:15:00Z") // Monday 10:15 in Sydney

test("relative days and times are local to Sydney, including the default next hour", () => {
  expect(parseDue("today", monday).due).toBe("2027-01-04 11:00")
  expect(parseDue("tonight", monday).due).toBe("2027-01-04 18:00")
  expect(parseDue("tomorrow", monday)).toEqual({
    due: "2027-01-05 09:00",
    at: Date.parse("2027-01-04T22:00:00Z"),
  })
  expect(parseDue("Thursday at 4:30pm", monday).due).toBe("2027-01-07 16:30")
  expect(parseDue("next Monday", monday).due).toBe("2027-01-11 09:00")
  expect(parseDue("Thu, 7 Jan 2027 12am", monday).due).toBe("2027-01-07 00:00")
  expect(parseDue("5 January", Date.parse("2026-12-30Z")).due).toBe("2027-01-05 09:00")
  expect(parseDue("2027-07-01 09:30", monday).at).toBe(Date.parse("2027-06-30T23:30:00Z"))
})

test("ask rather than guess about ambiguous, mismatched, impossible or past dates", () => {
  expect(() => parseDue("Monday", monday)).toThrow("2027-01-04 or 2027-01-11")
  expect(() => parseDue("next Thursday", monday)).toThrow("2027-01-07 or 2027-01-14")
  for (const words of [
    "Friday 7 Jan",
    "1 January",
    "2027-02-29",
    "today 10:15",
    "tomorrow at 4",
    "tomorrow 24:00",
    "tomorrow 11:60",
    "tonight 16pm",
    "tonight 11am",
    "2027-04-04 02:30",
    "2027-10-03 02:30",
  ])
    expect(() => parseDue(words, monday)).toThrow(/^Invalid follow-up:/)
})

test("the next Monday 9am is strictly future, even across both clock changes", () => {
  const summer = Date.parse("2027-01-03T22:00:00Z")
  expect(nextMonday(summer - 1)).toBe(summer)
  expect(nextMonday(summer)).toBe(Date.parse("2027-01-10T22:00:00Z"))
  expect(nextMonday(Date.parse("2027-04-02Z"))).toBe(Date.parse("2027-04-04T23:00:00Z"))
  expect(nextMonday(Date.parse("2027-10-02Z"))).toBe(Date.parse("2027-10-03T22:00:00Z"))
})

// Real SQLite with just the cursor methods used in the Durable Object.
function fixture() {
  const db = new Database(":memory:")
  const sql = {
    exec(query: string, ...values: Array<string | number | null>) {
      const rows = db.query(query).all(...values)
      return { toArray: () => rows, one: () => rows[0] }
    },
  } as unknown as SqlStorage
  const task = { id: "abcd", type: "todo", text: "Book ferry", checked: false }
  const page = {
    id: "pg_aaaaaaaa",
    title: "Harbour walk",
    markdown: "Ferry at 10am",
    format: "rich",
    archived: false,
    blocks: [task],
    source: "Trip",
  }
  const source = {
    id: "pg_bbbbbbbb",
    title: "Timetable",
    markdown: "10am",
    archived: false,
    source: "10am",
  }
  const writes: unknown[][] = []
  const ops = {
    async readPage(space: string, id: string) {
      expect(space).toBe("personal")
      if (id === source.id) return source
      return page
    },
    async setTodo(...args: unknown[]) {
      writes.push(args)
      task.checked = true
    },
  } as unknown as Operations
  const engine = () => new FollowUps(sql, ops)
  const proposal = { id: "one", page: page.id, todo: task.id, due: "tomorrow" }
  return { engine, cards: () => new Cards(sql, ops), proposal, page, task, source, writes }
}

test("a late answer cannot revive a dismissed, outdated or interrupted page review", async () => {
  for (const action of ["dismiss", "edit", "restart"]) {
    const { cards, page } = fixture()
    const review = await cards().propose("ferry", "turn", "When should I leave?", {
      kind: "review",
      page: page.id,
    })
    // Deliver the wake-ups ourselves, including one while the model is busy.
    await cards().queue(review!, { async push() {} } as unknown as LifecycleJobs)
    let calls = 0
    const infer = async (): Promise<string> => {
      calls++
      if (calls === 1) {
        if (action === "dismiss") cards().dismiss("ferry")
        if (action === "edit") page.markdown = "Ferry at 8am"
        if (action === "restart") await cards().run("ferry", infer)
      }
      return "Leave at 9am"
    }
    await cards().run("ferry", infer)
    await cards().run("ferry", infer)
    expect(calls).toBe(1)
    const result = cards().get("ferry")
    if (action === "dismiss") expect(result).toBeNull()
    else {
      expect(result?.state).toBe(action === "edit" ? "changed" : "failed")
      expect(result?.result).not.toContain("Leave at 9am")
    }
  }
})

test("weekly reviews use current pages once per Sydney date and stop after the approved runs", async () => {
  setSystemTime(monday)
  try {
    const { cards, page, source } = fixture()
    const propose = (due: string) =>
      cards().propose("walk", "turn", "When?", {
        kind: "review",
        page: page.id,
        additional: [source.id],
        due,
        weeks: 2,
      })
    await expect(propose("28 March 2027 at 2:30am")).rejects.toThrow(/twice/)
    const review = await propose("29 March 2027 at 9am")
    await cards().queue(review!, { async push() {} } as unknown as LifecycleJobs)
    const reads: string[] = []
    const wake = () =>
      cards().run("walk", async (_, pages) => {
        reads.push(pages[1]!.markdown)
        return pages[1]!.markdown
      })
    const first = Date.parse("2027-03-29T09:00:00+11:00")
    const last = Date.parse("2027-04-05T09:00:00+10:00")
    expect(await wake()).toEqual({ rescheduleAt: first })
    setSystemTime(first)
    expect(await wake()).toEqual({ rescheduleAt: last })
    expect(await wake()).toEqual({ rescheduleAt: last })
    expect(cards().get("walk")).toMatchObject({
      state: "queued",
      weeks: 1,
      due: "2027-04-05 09:00",
    })
    source.markdown = "11am"
    setSystemTime(last)
    expect(await wake()).toBeUndefined()
    await wake()
    expect(reads).toEqual(["10am", "11am"])
    expect(
      cards()
        .list()
        .map((c) => c.result),
    ).toEqual(["10am", "11am"])
  } finally {
    setSystemTime()
  }
})

test("only a stable to-do on the exact active rich page can be followed", async () => {
  const { engine, proposal, page, task } = fixture()
  const f = engine()
  for (const input of [{ page: "trip" }, { page: "pg_cccccccc" }, { todo: "abcd.0" }]) {
    await expect(f.propose({ ...proposal, ...input })).rejects.toThrow(/^Invalid follow-up:/)
  }
  page.format = "simple"
  await expect(f.propose(proposal)).rejects.toThrow(/^Invalid follow-up:/)
  page.format = "rich"
  task.checked = true
  await expect(f.propose(proposal)).rejects.toThrow(/^Invalid follow-up:/)
  expect(await f.list()).toEqual([])
})

test("one card survives replay, late and repeated wakes, edits and rescheduling", async () => {
  setSystemTime(monday)
  try {
    const { engine, proposal, writes } = fixture()
    const f = engine()
    const proposed = await f.propose(proposal)
    expect(f.next()).toBeNull()
    const saved = await f.change({ ...proposed, action: "save" })
    expect(await engine().propose(proposal)).toEqual(saved)
    const first = Date.parse("2027-01-04T22:00:00Z")
    expect(f.next()).toBe(first)
    setSystemTime(first + 5 * 60_000)
    const [due] = await engine().list()
    expect(due).toMatchObject({ state: "due", late: true, revision: saved.revision + 1 })
    expect(await f.list()).toEqual([due!])
    expect(f.next()).toBeNull()
    const edited = await f.change({ ...due!, action: "save", draft: "Call first" })
    expect(edited.state).toBe("due")
    const moved = await f.change({ ...edited, action: "save", due: "tomorrow" })
    expect(moved.late).toBeUndefined()
    expect(f.next()).toBe(first + 86_400_000)
    expect(await f.list()).toEqual([moved])
    const cancelled = await f.change({ ...moved, action: "cancel" })
    setSystemTime(first + 2 * 86_400_000)
    expect(await f.list()).toEqual([cancelled])
    expect(f.next()).toBeNull()
    expect(writes).toEqual([])
  } finally {
    setSystemTime()
  }
})

test("an old wake ignores a moved card and checks the draft's own page before returning it", async () => {
  setSystemTime(monday)
  try {
    const { engine, proposal, page } = fixture()
    const f = engine()
    const first = await f.change({ ...(await f.propose(proposal)), action: "save" })
    const old = f.next()!
    const second = await f.propose({ ...proposal, id: "two", draft: "See you at 10" })
    const saved = await f.change({ ...second, action: "save", due: "Wednesday" })
    const moved = await f.change({ ...first, action: "save", due: "Thursday" })
    expect(f.next()).toBe(parseDue(saved.due).at)
    setSystemTime(old)
    expect(await f.list()).toEqual([moved, saved])
    setSystemTime(f.next()!)
    page.source = "Trip time changed"
    const [review, other] = await f.list()
    expect(review).toMatchObject({ id: saved.id, state: "changed", draft: saved.draft })
    expect(other).toEqual(moved)
    expect(f.next()).toBe(parseDue(moved.due).at)
  } finally {
    setSystemTime()
  }
})

test("a stale review cannot overwrite the draft or tick a reworded to-do", async () => {
  const { engine, proposal, source, task, writes } = fixture()
  const f = engine()
  const proposed = await f.propose({ ...proposal, draft: "Meet at 10", source: source.id })
  source.source = "noon"
  await expect(f.change({ ...proposed, action: "save", draft: "old" })).rejects.toThrow(
    /^Conflict:/,
  )
  const [review] = await f.list()
  expect(review).toMatchObject({ state: "changed", draft: "Meet at 10" })
  const saved = await f.change({ ...review!, action: "save", draft: "Meet at noon" })
  task.text = "Check times"
  await expect(f.change({ ...saved, action: "done" })).rejects.toThrow(/^Conflict:/)
  const [changed] = await f.list()
  expect(changed).toMatchObject({ state: "changed", title: task.text, draft: "Meet at noon" })
  expect(f.next()).toBeNull()
  expect(writes).toEqual([])
  const confirmed = await f.change({ ...changed!, action: "save" })
  const done = f.change({ ...confirmed, action: "done" })
  const cancel = engine().change({ ...confirmed, action: "cancel" })
  expect((await done).state).toBe("done")
  await expect(cancel).rejects.toThrow(/^Conflict:/)
  expect(writes).toEqual([["personal", proposal.page, task.id, "Check times", { checked: true }]])
})

test("closing on the page, deleting or archiving cannot reopen or redirect a reminder", async () => {
  for (const action of ["tick", "delete", "archive"]) {
    const { engine, proposal, page, task, writes } = fixture()
    const f = engine()
    await f.change({ ...(await f.propose(proposal)), action: "save" })
    if (action === "tick") task.checked = true
    if (action === "delete") page.blocks = [{ ...task, id: "efgh" }]
    if (action === "archive") page.archived = true
    const [closed] = await f.list()
    expect(closed?.state).toBe(action === "tick" ? "done" : "cancelled")
    task.checked = page.archived = false
    page.blocks = [task]
    expect(await f.list()).toEqual([closed!])
    expect(f.next()).toBeNull()
    expect(writes).toEqual([])
  }
})
