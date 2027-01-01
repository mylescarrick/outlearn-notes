import type { LifecycleJobs } from "agents/lifecycle"
import { parseDue } from "./followups"
import type { Operations } from "./ops"

type Card = {
  id: string
  turn: string
  text: string
  revision: number
  state: "proposed" | "saved" | "queued" | "running" | "ready" | "changed" | "failed"
  kind: "memory" | "review"
  source?: { id: string; title: string }
  due?: string
  result?: string
}
type Row = { data: string; stamp: string; at: number }

// The model can propose work but cannot schedule it. A review gets one
// approved page, not the conversation, other pages, tools or credentials.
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

  private update(card: Card, state: Card["state"], result?: string) {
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
    input: { kind: "memory"; page?: string } | { kind: "review"; page: string; due?: string },
  ) {
    if (this.row(id)) return this.get(id)
    if (!text.trim()) throw new Error("Give the words to remember or a question to review.")
    const page = input.page === undefined ? null : await this.read(input.page)
    if (input.page !== undefined && !page) throw new Error("Choose an active personal page by ID.")
    if (input.kind === "memory" && page && !page.markdown.includes(text.trim()))
      throw new Error("Quote the exact words from the page.")
    if (input.kind === "review" && page && page.markdown.length > 20_000)
      throw new Error("Choose a page under 20,000 characters.")
    const when = input.kind === "review" && input.due ? parseDue(input.due) : null
    const card: Card = {
      id,
      turn,
      text: text.trim(),
      revision: 1,
      state: "proposed",
      kind: input.kind,
      ...(page && { source: page.source }),
      ...(when && { due: when.due }),
    }
    this.sql.exec(
      "INSERT OR IGNORE INTO cards (id, data, stamp, at) VALUES (?, ?, ?, ?)",
      id,
      JSON.stringify(card),
      page?.stamp ?? "",
      when?.at ?? 0,
    )
    return this.get(id)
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

  async run(id: string, infer: (question: string, page: string) => Promise<string>) {
    const card = this.get(id)
    if (!card?.source) return
    // A lost reply may already have cost money. Do not repeat the charge.
    if (card.state === "running") {
      this.update(card, "failed", "The review was interrupted. Ask again to retry.")
      return
    }
    if (card.state !== "queued") return
    const { stamp } = this.row(id)!
    this.update(card, "running")
    const running = this.get(id)!
    try {
      const page = await this.read(card.source.id)
      if (this.get(id)?.state !== "running") return
      if (page?.stamp === stamp) {
        const answer = await infer(card.text, page.markdown)
        if ((await this.read(card.source.id))?.stamp === stamp) {
          this.update(running, "ready", answer)
          return
        }
      }
      this.update(running, "changed", "The page changed or is unavailable. Ask for a fresh review.")
    } catch {
      this.update(running, "failed", "Guillam couldn’t finish the review. Ask again to retry.")
    }
  }
}
