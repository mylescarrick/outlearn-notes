import type { Operations } from "./ops"

export type FollowUp = {
  id: string
  page: string
  todo: string
  title: string
  draft: string
  due: string
  state: "proposed" | "scheduled" | "due" | "done" | "cancelled" | "changed"
  revision: number
  source?: string
  turn?: string
  late?: boolean
}

type Proposal = Pick<FollowUp, "id" | "page" | "todo" | "due" | "source" | "turn"> & {
  draft?: string
}
type Change = {
  id: string
  revision: number
  action: "save" | "cancel" | "done"
  due?: string
  draft?: string
}

const invalid = (why: string) => new Error(`Invalid follow-up: ${why}`)
const stale = () => new Error("Conflict: this follow-up has changed. Check it again.")

// Sydney calendar days, not elapsed 24-hour periods: the clocks can change in between.
const clock = new Intl.DateTimeFormat("en-AU", {
  timeZone: "Australia/Sydney",
  year: "numeric",
  month: "2-digit",
  day: "2-digit",
  hour: "2-digit",
  minute: "2-digit",
  hourCycle: "h23",
})
function local(ms: number) {
  const p = Object.fromEntries(clock.formatToParts(ms).map(({ type, value }) => [type, value]))
  return `${p.year}-${p.month}-${p.day} ${p.hour}:${p.minute}`
}

// A Sydney wall time must round-trip with exactly one of standard or daylight time.
function instant(due: string) {
  const wall = Date.parse(`${due.replace(" ", "T")}Z`)
  if (!Number.isFinite(wall)) throw invalid("Choose a real date and time in Sydney.")
  const times = [10, 11].map((h) => wall - h * 3_600_000).filter((ms) => local(ms) === due)
  if (!times.length) throw invalid("That date or time doesn't exist in Sydney.")
  if (times.length > 1) throw invalid("That time happens twice in Sydney. Pick another time.")
  return times[0]!
}

const weekday = (date: string) => new Date(date).getUTCDay()
const addDays = (date: string, n: number) =>
  new Date(Date.parse(date) + n * 86_400_000).toISOString().slice(0, 10)

// Validate the entire series before asking someone to approve it. A later
// Sunday can have a missing or repeated hour even if the first one is fine.
export function weeklyDates(first: string, count: number) {
  return Array.from({ length: count }, (_, i) => {
    const due = addDays(first.slice(0, 10), i * 7) + first.slice(10)
    return { due, at: instant(due) }
  })
}

export function nextMonday(now: number): number {
  const today = local(now).slice(0, 10)
  const monday = addDays(today, (8 - weekday(today)) % 7)
  const at = instant(`${monday} 09:00`)
  return at > now ? at : instant(`${addDays(monday, 7)} 09:00`)
}

const days = ["sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday"]
const months = [
  "january",
  "february",
  "march",
  "april",
  "may",
  "june",
  "july",
  "august",
  "september",
  "october",
  "november",
  "december",
]
const named = (names: string[], word: string) =>
  names.findIndex((name) => word === name || word === name.slice(0, 3))
const pad = (n: number) => String(n).padStart(2, "0")

function dayFor(words: string, today: string): string {
  if (/^\d{4}-\d{2}-\d{2}$/.test(words)) return words
  if (words === "today" || words === "tonight") return today
  if (words === "tomorrow") return addDays(today, 1)
  const day = named(days, words.replace(/^(this coming|coming|this|next) /, ""))
  if (day >= 0) {
    const ahead = (day - weekday(today) + 7) % 7
    const next = words.startsWith("next ")
    if (!ahead && next) return addDays(today, 7)
    if (!ahead || next) {
      throw invalid(
        `Which date do you mean: ${addDays(today, ahead)} or ${addDays(today, ahead + 7)}?`,
      )
    }
    return addDays(today, ahead)
  }
  const date = words.match(
    /^(?:([a-z]+) )?(\d{1,2})(?:st|nd|rd|th)?(?: of)? ([a-z]+)(?: (\d{4}))?$/,
  )
  if (date) {
    const [, wd, d, month, year] = date
    const m = named(months, month!) + 1
    const on = (y: number) => `${y}-${pad(m)}-${pad(Number(d))}`
    const y = Number(year ?? today.slice(0, 4))
    // In December, "5 January" means next year. Don't roll over a date just gone.
    const when = !year && on(y) < today && on(y + 1) <= addDays(today, 183) ? on(y + 1) : on(y)
    if (m && (!wd || named(days, wd) === weekday(when))) return when
  }
  throw invalid("Give one clear day, such as tomorrow or YYYY-MM-DD, and a Sydney time.")
}

export function parseDue(words: string, now = Date.now()): { due: string; at: number } {
  const here = local(now)
  const clean = words
    .trim()
    .toLowerCase()
    .replace(/\s+/g, " ")
    .replace(/^(on|by|due) /, "")
  const time = clean.match(/ (?:at )?(\d{1,2})(?::(\d{2}))? ?(am|pm)?$/)
  const day = (time ? clean.slice(0, time.index) : clean).replace(/[.,]/g, "")
  const date = dayFor(day, here.slice(0, 10))
  let hhmm = day === "tonight" ? "18:00" : "09:00"
  if (time) {
    let hour = Number(time[1])
    if (time[3]) {
      if (hour < 1 || hour > 12) throw invalid("Choose an hour from 1 to 12 for am or pm.")
      hour = (hour % 12) + (time[3] === "pm" ? 12 : 0)
    } else if (!time[2]) {
      throw invalid("Give the time as HH:mm or say am or pm.")
    }
    if (day === "tonight" && hour < 12) throw invalid("Give an evening time for tonight.")
    hhmm = `${pad(hour)}:${time[2] ?? "00"}`
  } else if (date === here.slice(0, 10) && here.slice(11) >= hhmm) {
    const hour = Number(here.slice(11, 13)) + 1
    hhmm = hour === 24 ? "23:59" : `${pad(hour)}:00`
  }
  const due = `${date} ${hhmm}`
  const at = instant(due)
  if (at <= now) throw invalid("That time has passed. Pick a later one.")
  return { due, at }
}

// A read cache lasts for one reconciliation only. The Space can resolve paths as
// well as IDs; a path or a positional Markdown task must never become a target.
type Page = Awaited<ReturnType<Operations["readPage"]>>
function pages(ops: Operations) {
  const cache = new Map<string, Promise<Page | null>>()
  async function read(id: string) {
    if (!/^pg_[a-z0-9]{8}$/.test(id)) return null
    try {
      const p = await ops.readPage("personal", id)
      return p.id === id && !p.archived ? p : null
    } catch (e) {
      if (e instanceof Error && e.message.startsWith("No page ")) return null
      throw e
    }
  }
  return (id: string) => {
    if (!cache.has(id)) cache.set(id, read(id))
    return cache.get(id)!
  }
}

// A draft without a separate source relies on the to-do's own page. Keep a
// fingerprint, not a second copy of the note. null means the source is gone.
async function fingerprint(read: ReturnType<typeof pages>, item: Proposal) {
  if (!item.source && !item.draft) return ""
  const source = await read(item.source || item.page)
  if (!source) return null
  const bytes = new TextEncoder().encode(source.source)
  const hash = await crypto.subtle.digest("SHA-256", bytes)
  return btoa(String.fromCharCode(...new Uint8Array(hash)))
}

async function inspect(read: ReturnType<typeof pages>, item: Proposal) {
  const page = await read(item.page)
  const block = page?.blocks.find((b) => b.id === item.todo)
  if (
    page?.format !== "rich" ||
    !block ||
    !("type" in block) ||
    block.type !== "todo" ||
    item.todo.includes(".") ||
    typeof block.text !== "string" ||
    !block.text.trim()
  )
    return null
  const checked = block.checked === true
  return { title: block.text, checked, stamp: checked ? null : await fingerprint(read, item) }
}

type Row = { data: string; at: number; stamp: string | null }
const closed = (f: FollowUp) => f.state === "done" || f.state === "cancelled"

// Calls on the same Assistant can interleave at the RPCs to the Space. In
// particular, don't accept a cancellation while a tick is in flight, even
// when the two calls constructed separate FollowUps over the same storage.
const pending = new WeakMap<SqlStorage, Promise<void>>()

export class FollowUps {
  constructor(
    private sql: SqlStorage,
    private ops: Operations,
  ) {
    sql.exec(`CREATE TABLE IF NOT EXISTS followups (
      id TEXT PRIMARY KEY, state TEXT NOT NULL, at INTEGER NOT NULL, data TEXT NOT NULL, stamp TEXT
    )`)
  }

  private async serial<T>(run: () => Promise<T>): Promise<T> {
    const previous = pending.get(this.sql)
    const { promise, resolve } = Promise.withResolvers<void>()
    pending.set(this.sql, promise)
    await previous
    try {
      return await run()
    } finally {
      resolve()
    }
  }

  private get(id: string) {
    return this.sql.exec<Row>("SELECT * FROM followups WHERE id = ?", id).toArray()[0]
  }

  // Replacing the one row gives each change a fresh rowid, even in the same millisecond.
  private put(item: FollowUp, at: number, stamp: string | null) {
    const next = { ...item, revision: item.revision + 1 }
    this.sql.exec(
      "INSERT OR REPLACE INTO followups (id, state, at, data, stamp) VALUES (?, ?, ?, ?, ?)",
      next.id,
      next.state,
      at,
      JSON.stringify(next),
      stamp,
    )
    return next
  }

  next(): number | null {
    return this.sql
      .exec<{ at: number | null }>("SELECT min(at) AS at FROM followups WHERE state = 'scheduled'")
      .one().at
  }

  propose(input: Proposal): Promise<FollowUp> {
    return this.serial(async () => {
      const { id, page, todo, draft = "", source, turn } = input
      if (!id || !page || !todo) throw invalid("Give a follow-up ID, page ID and to-do ID.")
      const existing = this.get(id)
      if (existing) {
        const f = JSON.parse(existing.data) as FollowUp
        if (f.page !== page || f.todo !== todo) throw stale()
        return f
      }
      const current = await inspect(pages(this.ops), input)
      if (!current)
        throw invalid("Choose a to-do block on an active rich page in your personal Space.")
      if (current.checked) throw invalid("That to-do is already done.")
      if (current.stamp === null)
        throw invalid("Choose an active source page in your personal Space.")
      const { due, at } = parseDue(input.due)
      return this.put(
        {
          id,
          page,
          todo,
          title: current.title,
          draft,
          due,
          state: "proposed",
          revision: 0,
          ...(source ? { source } : {}),
          ...(turn ? { turn } : {}),
        },
        at,
        current.stamp,
      )
    })
  }

  // A changed draft stays as the person last edited it. A fresh revision is
  // needed to confirm it against the new words or source, even if it changes again.
  private async reconcile(row: Row, read: ReturnType<typeof pages>) {
    const item = JSON.parse(row.data) as FollowUp
    const current = await inspect(read, item)
    if (!current || current.checked) {
      return this.put({ ...item, state: current ? "done" : "cancelled" }, row.at, row.stamp)
    }
    if (current.title !== item.title || current.stamp !== row.stamp) {
      return this.put({ ...item, title: current.title, state: "changed" }, row.at, current.stamp)
    }
    const now = Date.now()
    if (item.state === "scheduled" && row.at <= now) {
      const late = now - row.at >= 5 * 60_000
      return this.put({ ...item, state: "due", late }, row.at, row.stamp)
    }
    return item
  }

  list(): Promise<FollowUp[]> {
    return this.serial(async () => {
      const read = pages(this.ops)
      const rows = this.sql
        .exec<Row>("SELECT * FROM followups WHERE state NOT IN ('done','cancelled') ORDER BY rowid")
        .toArray()
      for (const row of rows) await this.reconcile(row, read)
      return this.sql
        .exec<Row>(
          `SELECT data FROM followups WHERE state NOT IN ('done','cancelled')
        OR rowid IN (SELECT rowid FROM followups WHERE state IN ('done','cancelled') ORDER BY rowid DESC LIMIT 20)
        ORDER BY rowid DESC`,
        )
        .toArray()
        .map((row) => JSON.parse(row.data) as FollowUp)
    })
  }

  change(input: Change): Promise<FollowUp> {
    return this.serial(async () => {
      const row = this.get(input.id)
      if (!row) throw invalid("No such follow-up.")
      const before = JSON.parse(row.data) as FollowUp
      if (before.revision !== input.revision || closed(before)) throw stale()
      const read = pages(this.ops)
      const item = await this.reconcile(row, read)
      if (item.revision !== input.revision) throw stale()
      if (input.action === "cancel") {
        return this.put({ ...item, state: "cancelled" }, row.at, row.stamp)
      }
      if (input.action === "done") {
        if (item.state !== "scheduled" && item.state !== "due")
          throw invalid("Review and save this follow-up first.")
        try {
          await this.ops.setTodo("personal", item.page, item.todo, item.title, { checked: true })
        } catch (e) {
          if (e instanceof Error && /^(Conflict:|No page )/.test(e.message)) throw stale()
          throw e
        }
        return this.put({ ...item, state: "done" }, row.at, row.stamp)
      }
      if (input.action !== "save") throw invalid("Choose save, cancel or done.")
      if (row.stamp === null) throw invalid("The draft's source is no longer available.")
      const draft = input.draft ?? item.draft
      const { due, at } =
        input.due === undefined || input.due === item.due
          ? { due: item.due, at: row.at }
          : parseDue(input.due)
      const stamp =
        !!draft === !!item.draft ? row.stamp : await fingerprint(read, { ...item, draft })
      if (item.state === "due" && at === row.at) {
        return draft === item.draft ? item : this.put({ ...item, draft }, at, stamp)
      }
      if (at <= Date.now()) throw invalid("That time has passed. Pick a later one.")
      if (item.state === "scheduled" && at === row.at && draft === item.draft) return item
      const { late: _, ...rest } = item
      return this.put({ ...rest, due, draft, state: "scheduled" }, at, stamp)
    })
  }
}
