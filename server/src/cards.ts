import type { LifecycleJobs } from "agents/lifecycle"
import { parseDue, weeklyDates } from "./followups"
import { randomId } from "./format"
import { PAUSED } from "./inference"
import type { Operations } from "./ops"

type Source = { id: string; title: string }
type Card = {
  id: string
  turn: string
  text: string
  revision: number
  state: "proposed" | "saved" | "queued" | "running" | "ready" | "changed" | "failed"
  kind: "memory" | "review"
  source?: Source
  additional?: Source[]
  weeks?: number
  due?: string
  result?: string
}
type Row = { data: string; stamp: string; at: number }

// Only the app handles approvals. Chat needs the sources for citations,
// but never the card's approval or conversation identifiers.
export function chatCard(card: Card | null) {
  if (!card) return null
  const { id, turn, revision, ...details } = card
  return details
}

// The model can propose work but cannot schedule it. A review gets only
// approved pages, not the conversation, tools or credentials.
export class Cards {
  constructor(
    private sql: SqlStorage,
    private ops: Pick<Operations, "readPage">,
  ) {
    sql.exec(`CREATE TABLE IF NOT EXISTS cards (
      id TEXT PRIMARY KEY, data TEXT, stamp TEXT NOT NULL, at INTEGER NOT NULL
    )`)
  }

  private row(id: string) {
    return this.sql.exec<Row>("SELECT * FROM cards WHERE id = ?", id).toArray()[0]
  }

  get(id: string) {
    const data = this.row(id)?.data
    return data ? (JSON.parse(data) as Card) : null
  }

  list() {
    return this.sql
      .exec<Row>("SELECT data FROM cards WHERE data IS NOT NULL ORDER BY rowid DESC")
      .toArray()
      .map((r) => JSON.parse(r.data) as Card)
  }

  // Keep just the ID after dismissal so Pi replay cannot revive the card.
  dismiss(id: string) {
    this.sql.exec("UPDATE cards SET data = NULL, stamp = '' WHERE id = ?", id)
  }

  private update(card: Card, state: Card["state"], result?: string): undefined {
    const next = { ...card, state, revision: card.revision + 1, result }
    // Dismissal may have won while reading a page or waiting on inference.
    this.sql.exec(
      "UPDATE cards SET data = ? WHERE id = ? AND json_extract(data, '$.revision') = ?",
      JSON.stringify(next),
      card.id,
      card.revision,
    )
  }

  private async read(id: string) {
    if (!/^pg_[a-z0-9]{8}$/.test(id)) return null
    const page = await this.ops.readPage("personal", id).catch((e: unknown) => {
      if (e instanceof Error && e.message.startsWith("No page ")) return null
      throw e
    })
    if (!page || page.archived || page.id !== id) return null
    const bytes = new TextEncoder().encode(JSON.stringify([page.title, page.markdown]))
    const hash = await crypto.subtle.digest("SHA-256", bytes)
    return {
      source: { id, title: page.title },
      markdown: page.markdown,
      stamp: btoa(String.fromCharCode(...new Uint8Array(hash))),
    }
  }

  async propose(
    id: string,
    turn: string,
    text: string,
    input:
      | { kind: "memory"; page?: string }
      | { kind: "review"; page: string; additional?: string[]; due?: string; weeks?: number },
  ) {
    if (this.row(id)) return this.get(id)
    if (!text.trim()) throw new Error("Give the words to remember or a question to review.")
    const ids = input.page === undefined ? [] : [input.page]
    if (input.kind === "review") ids.push(...(input.additional ?? []))
    if (ids.length > 4 || new Set(ids).size !== ids.length)
      throw new Error("Choose up to four distinct personal pages.")
    const pages = await this.readAll(ids)
    if (!pages) throw new Error("Choose active personal pages by ID.")
    const [page, ...more] = pages
    if (input.kind === "memory" && page && !page.markdown.includes(text.trim()))
      throw new Error("Quote the exact words from the page.")
    if (input.kind === "review" && pages.some((p) => p.markdown.length > 20_000))
      throw new Error("Choose pages of at most 20,000 characters each.")
    const when = input.kind === "review" && input.due ? parseDue(input.due) : null
    const weeks = input.kind === "review" ? input.weeks : undefined
    if (weeks !== undefined) {
      if (!when || !Number.isInteger(weeks) || weeks < 2 || weeks > 4)
        throw new Error("Give a first date and a total of two to four weekly reviews.")
      weeklyDates(when.due, weeks)
    }
    const card: Card = {
      id,
      turn,
      text: text.trim(),
      revision: 1,
      state: "proposed",
      kind: input.kind,
      ...(page && { source: page.source }),
      ...(more.length && { additional: more.map((p) => p.source) }),
      ...(weeks && { weeks }),
      ...(when && { due: when.due }),
    }
    this.sql.exec(
      "INSERT OR IGNORE INTO cards (id, data, stamp, at) VALUES (?, ?, ?, ?)",
      id,
      JSON.stringify(card),
      pages.map((p) => p.stamp).join(":"),
      when?.at ?? 0,
    )
    return this.get(id)
  }

  private async readAll(ids: string[]) {
    const pages = await Promise.all(ids.map((id) => this.read(id)))
    return pages.every((p) => p !== null) ? pages : null
  }

  async checkQuote(card: Card) {
    if (!card.source) return
    const stamp = this.row(card.id)!.stamp
    if ((await this.read(card.source.id))?.stamp !== stamp) {
      this.update(card, "changed", "The page changed. Check the quote before asking again.")
      throw new Error("Conflict: the source changed. Nothing was saved.")
    }
  }

  // Only unchanged lines still have a verbatim source. A manual correction
  // also invalidates pending suggestions from the old conversation.
  remember(text: string, accepted?: Card) {
    const lines = new Set(text.split("\n"))
    for (const card of this.list()) {
      if (card.kind !== "memory") continue
      if (card.id === accepted?.id) this.update(card, "saved")
      else if (card.state === "saved" ? !lines.has(card.text) : !accepted || lines.has(card.text))
        this.dismiss(card.id)
    }
  }

  async queue(card: Card, jobs: LifecycleJobs) {
    const { at } = this.row(card.id)!
    if (at && at <= Date.now())
      throw new Error("Conflict: that time has passed. Ask for a new review.")
    this.update(card, "queued")
    await jobs.push({
      id: `review:${card.id}`,
      fn: "review",
      time: at || Date.now(),
      payload: card.id,
      singleflight: true,
      hungTimeoutSeconds: 90,
    })
  }

  async run(
    id: string,
    infer: (question: string, pages: Array<{ title: string; markdown: string }>) => Promise<string>,
  ) {
    const card = this.get(id)
    if (!card?.source) return
    // A lost reply may already have cost money. Do not repeat the charge.
    if (card.state === "running") {
      this.update(card, "failed", "The review was interrupted. Ask again to retry.")
      return
    }
    if (card.state !== "queued") return
    const { stamp, at } = this.row(id)!
    if (at > Date.now()) return { rescheduleAt: at }
    this.update(card, "running")
    const running = this.get(id)!
    try {
      const sources = [card.source, ...(card.additional ?? [])]
      const ids = sources.map((p) => p.id)
      const pages = await this.readAll(ids)
      if (this.get(id)?.revision !== running.revision) return
      // One-off approvals are for a snapshot. Weekly approvals explicitly
      // cover updated contents, but never a renamed or substituted page.
      const changed = () =>
        this.update(
          running,
          "changed",
          "A source changed or is unavailable. Ask for a fresh review.",
        )
      if (
        !pages ||
        pages.some((p, i) => p.source.title !== sources[i]!.title || p.markdown.length > 20_000) ||
        (!card.weeks && pages.map((p) => p.stamp).join(":") !== stamp)
      )
        return changed()
      const answer = await infer(
        card.text,
        pages.map((p) => ({ title: p.source.title, markdown: p.markdown })),
      )
      const after = await this.readAll(ids)
      if (this.get(id)?.revision !== running.revision) return
      if (!after?.every((p, i) => p.stamp === pages[i]!.stamp)) return changed()

      const remaining =
        card.weeks && card.due
          ? weeklyDates(card.due, card.weeks)
              .slice(1)
              .filter((d) => d.at > Date.now())
          : []
      const next = remaining[0]
      if (!next) return this.update(running, "ready", answer)

      // Keep each answer independently dismissible. Persist both
      // changes before yielding; replay will see the next date.
      const result = {
        ...running,
        id: randomId(12),
        state: "ready",
        result: answer,
        weeks: undefined,
      }
      const queued = {
        ...card,
        revision: running.revision + 1,
        weeks: remaining.length,
        due: next.due,
      }
      this.sql.exec(
        "INSERT INTO cards (id, data, stamp, at) VALUES (?, ?, '', 0)",
        result.id,
        JSON.stringify(result),
      )
      this.sql.exec(
        "UPDATE cards SET data = ?, at = ? WHERE id = ?",
        JSON.stringify(queued),
        next.at,
        id,
      )
      return { rescheduleAt: next.at }
    } catch (error) {
      this.update(
        running,
        "failed",
        error instanceof Error && error.message === PAUSED
          ? PAUSED
          : "Guillam couldn’t finish the review. Ask again to retry.",
      )
    }
  }
}
