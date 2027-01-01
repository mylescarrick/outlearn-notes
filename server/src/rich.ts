import { fromMarkdown } from "mdast-util-from-markdown"
import { gfmStrikethroughFromMarkdown } from "mdast-util-gfm-strikethrough"
import { gfmTableFromMarkdown } from "mdast-util-gfm-table"
import { gfmTaskListItemFromMarkdown } from "mdast-util-gfm-task-list-item"
import { gfmStrikethrough } from "micromark-extension-gfm-strikethrough"
import { gfmTable } from "micromark-extension-gfm-table"
import { gfmTaskListItem } from "micromark-extension-gfm-task-list-item"
import type { Nodes, PhrasingContent, RootContent } from "mdast"
import { FormatError, newBlockId, type Page } from "./format"

// Rich pages: a block document stored as JSON (spec/rich-format.md), with
// Markdown derived from it. Simple pages convert to rich losslessly.

export type Mark =
  | { from: number; to: number; type: "bold" | "italic" | "strike" | "code" | "underline" }
  | { from: number; to: number; type: "link"; url: string }
  | { from: number; to: number; type: "color"; color: string }
  | { from: number; to: number; type: "page"; page: string }

export type Text = { text: string; marks?: Array<Mark> }
// A table cell: one line of text with marks. The first row is the header.
export type Cell = Text
export type Align = "left" | "center" | "right" | null
type Base = { id: string; rev: number }
export type RichBlock = Base &
  (
    | ({ type: "paragraph" } & Text)
    | ({ type: "heading"; level: number } & Text)
    | ({ type: "bullet" | "numbered"; level?: number } & Text)
    | ({ type: "todo"; level?: number; checked?: boolean; notes?: Text } & Text)
    | ({ type: "quote" } & Text)
    | { type: "code"; lang?: string; text: string }
    | { type: "rule" }
    | { type: "image"; attachment: string; caption?: string; width?: number }
    | { type: "table"; align?: Array<Align>; widths?: Array<number>; rows: Array<Array<Cell>> }
    | { type: "markdown"; text: string }
    // A block from a newer writer, kept as is.
    | { type: string; [key: string]: unknown }
  )

export type RichPage = {
  format: "rich"
  version: 1
  id: string
  title: string
  tags: Array<string>
  extra: Record<string, unknown>
  blocks: Array<RichBlock>
}

const MARK_TYPES = ["bold", "italic", "strike", "code", "underline", "link", "color", "page"]
const TEXT_TYPES = new Set(["paragraph", "heading", "bullet", "numbered", "todo", "quote"])
export const LIST_TYPES = new Set(["bullet", "numbered", "todo"])
const KEY_ORDER = [
  "id",
  "rev",
  "type",
  "level",
  "checked",
  "lang",
  "attachment",
  "caption",
  "width",
  "align",
  "widths",
  "rows",
  "text",
  "marks",
  "notes",
]

const cps = (s: string) => Array.from(s)

// ── Reading and writing the JSON ──

export function readRich(source: string): RichPage {
  let data: unknown
  try {
    data = JSON.parse(source)
  } catch {
    throw new FormatError("rich page is not JSON")
  }
  const d = data as Partial<RichPage>
  if (d?.format !== "rich" || d.version !== 1) throw new FormatError("not a version 1 rich page")
  if (typeof d.id !== "string" || !/^pg_[a-z0-9]{8}$/.test(d.id)) {
    throw new FormatError("rich page id is missing or malformed")
  }
  if (typeof d.title !== "string") throw new FormatError("rich page title is missing")
  if (!Array.isArray(d.blocks)) throw new FormatError("rich page has no blocks")
  const seen = new Set<string>()
  const blocks = d.blocks.map((b) => {
    if (typeof b?.id !== "string" || typeof b.type !== "string") {
      throw new FormatError("a block needs an id and a type")
    }
    const block = normalizeBlock(b)
    if (seen.has(block.id)) block.id = newBlockId(seen)
    seen.add(block.id)
    return block
  })
  return {
    format: "rich",
    version: 1,
    id: d.id,
    title: d.title,
    tags: Array.isArray(d.tags) ? d.tags.filter((t) => typeof t === "string") : [],
    extra: d.extra && typeof d.extra === "object" ? d.extra : {},
    blocks,
  }
}

// A block with defaults filled, levels clamped and marks merged and sorted.
export function normalizeBlock(input: RichBlock): RichBlock {
  const b = { ...input } as Record<string, unknown> & RichBlock
  b.rev = typeof b.rev === "number" && b.rev >= 1 ? Math.floor(b.rev) : 1
  if (b.type === "heading") b.level = clamp(Number(b.level) || 1, 1, 6)
  if (b.type === "bullet" || b.type === "numbered" || b.type === "todo") {
    const level = clamp(Number(b.level) || 0, 0, 3)
    if (level === 0) delete b.level
    else b.level = level
  }
  if (b.type === "todo") {
    if (b.checked === true) b.checked = true
    else delete b.checked
    const notes = normalizeNotes(b.notes)
    if (notes) b.notes = notes
    else delete b.notes
  } else if (b.notes === null) delete b.notes
  if (TEXT_TYPES.has(b.type)) {
    b.text = typeof b.text === "string" ? b.text : ""
    const marks = normalizeMarks(
      Array.isArray(b.marks) ? (b.marks as Array<Mark>) : [],
      String(b.text),
    )
    if (marks.length > 0) b.marks = marks
    else delete b.marks
  }
  if (b.type === "code" && !b.lang) delete b.lang
  if (b.type === "table") normalizeTable(b)
  if (b.type === "image") {
    if (!b.caption) delete b.caption
    if (typeof b.width !== "number" || b.width <= 0 || b.width >= 1) delete b.width
  }
  return b
}

// A to-do's notes: text with line breaks and marks, or nothing when blank.
function normalizeNotes(input: unknown): Text | undefined {
  const n = input as Partial<Text> | null | undefined
  const text = typeof n?.text === "string" ? n.text.replace(/\r\n?/g, "\n").trimEnd() : ""
  if (!text) return undefined
  const marks = normalizeMarks(Array.isArray(n?.marks) ? n.marks : [], text).map(orderMark)
  return marks.length > 0 ? { text, marks } : { text }
}

export function joinText(parts: Array<Text>, between = "\n\n"): Text {
  const marks: Array<Mark> = []
  let text = ""
  parts.forEach((p, i) => {
    if (i > 0) text += between
    const by = cps(text).length
    text += p.text
    for (const m of p.marks ?? []) marks.push({ ...m, from: m.from + by, to: m.to + by })
  })
  return { text, marks }
}

// Notes as Markdown for agents, which `notesFromMarkdown` reads back.
export const notesMarkdown = ({ text, marks }: Text) =>
  inlineMarkdown(text, marks ?? []).replace(/ +$/gm, "")

// Notes from Markdown, a line at a time: links and emphasis become marks, and
// the rest, such as a list's dashes, stays as it's written.
export function notesFromMarkdown(markdown: string): Text {
  const lines = markdown.replace(/\r\n?/g, "\n").split("\n")
  return joinText(
    lines.map((line) => {
      const [, lead = "", rest = ""] = /^(\s*(?:(?:[-*+]|\d+[.)])\s+)?)(.*)$/.exec(line)!
      const [only, ...more] = parseMd(rest).children
      const read = only?.type === "paragraph" && more.length === 0 ? inline(only.children) : null
      return joinText([{ text: lead }, read ?? { text: rest }], "")
    }),
    "\n",
  )
}

// Keeps each to-do at most one level below the list item it's under, so its
// Markdown reads back as the same list. What was side by side stays so.
export function fitLevels(blocks: Array<RichBlock>) {
  let above: Array<{ was: number; now: number }> = []
  blocks.forEach((b, i) => {
    if (!LIST_TYPES.has(b.type)) {
      above = []
      return
    }
    const was = (b as { level?: number }).level ?? 0
    above = above.filter((a) => a.was < was)
    const now = b.type === "todo" ? Math.min(was, (above.at(-1)?.now ?? -1) + 1) : was
    above.push({ was, now })
    if (now !== was) blocks[i] = normalizeBlock({ ...b, level: now, rev: b.rev + 1 } as RichBlock)
  })
}

// Rows of cells, all as wide as the widest row (at least one row of one
// cell); a cell's line breaks become spaces, since GFM cells are one line.
function normalizeTable(b: Record<string, unknown>) {
  const rows = (Array.isArray(b.rows) ? b.rows : []).map((r) =>
    (Array.isArray(r) ? r : []).map((c: Partial<Cell>) => {
      const text = (typeof c?.text === "string" ? c.text : "").replace(/\r?\n/g, " ")
      const marks = normalizeMarks(Array.isArray(c?.marks) ? c.marks : [], text).map(orderMark)
      return marks.length > 0 ? { text, marks } : { text }
    }),
  )
  if (rows.length === 0) rows.push([])
  const width = Math.max(1, ...rows.map((r) => r.length))
  for (const r of rows) while (r.length < width) r.push({ text: "" })
  b.rows = rows
  const align = (Array.isArray(b.align) ? b.align : []).slice(0, width)
  const known = align.map((a) => (a === "left" || a === "center" || a === "right" ? a : null))
  while (known.length < width) known.push(null)
  if (known.some((a) => a !== null)) b.align = known
  else delete b.align
  b.widths = normalizeWidths(b.widths, width)
  if (b.widths === undefined) delete b.widths
}

// Each column's share of the table's width, to 3 decimals, summing to 1
// (scaled only when they're off by more than rounding). Left out when they
// don't fit the columns, or are all equal.
function normalizeWidths(widths: unknown, columns: number) {
  if (!Array.isArray(widths) || widths.length !== columns) return undefined
  if (!widths.every((w) => typeof w === "number" && Number.isFinite(w) && w > 0)) return undefined
  const sum = (widths as Array<number>).reduce((a, w) => a + w, 0)
  const scale = Math.abs(sum - 1) > 0.01 ? 1 / sum : 1
  const out = (widths as Array<number>).map((w) => Math.round(w * scale * 1000) / 1000)
  return out.every((w) => w === out[0]) || out.some((w) => w <= 0) ? undefined : out
}

const orderMark = (m: Mark): Mark => {
  const { from, to, type, ...rest } = m as Mark & Record<string, unknown>
  return { from, to, type, ...rest } as Mark
}

const clamp = (n: number, lo: number, hi: number) => Math.min(hi, Math.max(lo, Math.floor(n)))

const markKey = (m: Mark) =>
  m.type === "link"
    ? `link:${m.url}`
    : m.type === "color"
      ? `color:${m.color}`
      : m.type === "page"
        ? `page:${m.page}`
        : m.type

// Clips marks to the text, drops empty and unknown ones, lowercases colours,
// and merges overlapping or touching ranges of one kind.
export function normalizeMarks(marks: Array<Mark>, text: string): Array<Mark> {
  const len = cps(text).length
  const valid = marks
    .filter((m) => MARK_TYPES.includes(m.type))
    .map((m) => {
      const out = { ...m, from: clamp(m.from, 0, len), to: clamp(m.to, 0, len) } as Mark
      if (out.type === "color") out.color = out.color.toLowerCase()
      return out
    })
    .filter((m) => m.from < m.to)
    .filter((m) => m.type !== "color" || /^#[0-9a-f]{6}$/.test(m.color))
    .filter((m) => m.type !== "link" || m.url !== "")
    .sort((a, b) => markKey(a).localeCompare(markKey(b)) || a.from - b.from)
  const merged: Array<Mark> = []
  for (const m of valid) {
    const last = merged[merged.length - 1]
    if (last && markKey(last) === markKey(m) && m.from <= last.to) last.to = Math.max(last.to, m.to)
    else merged.push(m)
  }
  return merged.sort((a, b) => a.from - b.from || (a.type < b.type ? -1 : a.type > b.type ? 1 : 0))
}

const ordered = (b: RichBlock) => {
  const out: Record<string, unknown> = {}
  const obj = b as Record<string, unknown>
  for (const k of KEY_ORDER) if (obj[k] !== undefined) out[k] = obj[k]
  for (const k of Object.keys(obj)) if (!(k in out) && obj[k] !== undefined) out[k] = obj[k]
  if (Array.isArray(out.marks)) out.marks = (out.marks as Array<Mark>).map(orderMark)
  return out
}

// The canonical form: the document's fields on one line, then one line per block.
export function writeRich(page: RichPage): string {
  const head = JSON.stringify({
    format: "rich",
    version: 1,
    id: page.id,
    title: page.title,
    tags: page.tags,
    extra: page.extra,
  }).slice(0, -1)
  const blocks = page.blocks.map((b) => JSON.stringify(ordered(normalizeBlock(b))))
  return `${head},"blocks":[\n${blocks.join(",\n")}\n]}\n`
}

// ── Markdown out ──

// Each block's Markdown, joined into the page's top-level blocks: consecutive
// list items of one kind and consecutive quotes make one Markdown block.
export function richMarkdownBlocks(page: RichPage): Array<{ id: string; text: string }> {
  const out: Array<{ id: string; text: string; kind: string }> = []
  let counts: Array<number> = []
  for (const b of page.blocks) {
    const kind =
      b.type === "bullet" || b.type === "numbered" || b.type === "todo"
        ? "list"
        : b.type === "quote"
          ? "quote"
          : b.type === "paragraph"
            ? "paragraph"
            : "other"
    const last = out[out.length - 1]
    const joins = last && last.kind === kind && (kind === "list" || kind === "quote")
    if (kind !== "list" || !joins) counts = []
    const md = blockMarkdown(b, counts)
    if (joins) {
      last.text += kind === "quote" ? `\n>\n${md}` : `\n${md}`
    } else {
      out.push({ id: b.id, text: md, kind })
    }
  }
  return out.map(({ id, text }) => ({ id, text }))
}

export const richMarkdown = (page: RichPage) =>
  richMarkdownBlocks(page)
    .map((b) => b.text)
    .join("\n\n")

function blockMarkdown(b: RichBlock, counts: Array<number>): string {
  const t = b as RichBlock & { text?: string; marks?: Array<Mark>; level?: number }
  const inline = () => inlineMarkdown(t.text ?? "", t.marks ?? [], b.type === "heading")
  switch (b.type) {
    case "paragraph":
      return inline()
    case "heading":
      return `${"#".repeat(t.level ?? 1)} ${inline()}`
    case "bullet":
    case "numbered":
    case "todo": {
      const level = t.level ?? 0
      counts.length = level + 1
      counts[level] = (counts[level] ?? 0) + 1
      const marker =
        b.type === "numbered"
          ? `${counts[level]}. `
          : b.type === "todo"
            ? (b as { checked?: boolean }).checked
              ? "- [x] "
              : "- [ ] "
            : "- "
      // Continuation lines sit under the item's text.
      const indent = "   ".repeat(level)
      const item = `${indent}${marker}${inline().replace(/\n/g, `\n${indent}${" ".repeat(marker.length)}`)}`
      const { notes } = b as { notes?: Text }
      if (b.type !== "todo" || !notes) return item
      // Notes are paragraphs of the item. A line can't start with spaces
      // there, and the blank lines between them stay blank.
      const lines = inlineMarkdown(notes.text, notes.marks ?? [])
        .replace(/^[ \t]+/gm, "")
        .replace(/ +(?=\n\n)/g, "")
        .split("\n")
        .map((l) => (l ? `${indent}  ${l}` : ""))
      return `${item}\n\n${lines.join("\n")}`
    }
    case "quote":
      return `> ${inline().replace(/\n/g, "\n> ")}`
    case "code": {
      const text = String((b as { text: string }).text)
      const fence = "`".repeat(Math.max(3, longestRun(text, "`") + 1))
      return `${fence}${(b as { lang?: string }).lang ?? ""}\n${text}\n${fence}`
    }
    case "rule":
      return "---"
    case "image": {
      const i = b as { attachment: string; caption?: string }
      return `![${escapeText(i.caption ?? "")}](att:${i.attachment})`
    }
    case "table":
      return tableMarkdown(b as { align?: Array<Align>; rows: Array<Array<Cell>> })
    case "markdown":
      return String((b as { text: string }).text)
    default:
      return `<!-- unsupported block: ${b.type} -->`
  }
}

// A GFM table; the first row is the header.
function tableMarkdown(t: { align?: Array<Align>; rows: Array<Array<Cell>> }): string {
  const line = (cells: Array<string>) => `| ${cells.join(" | ")} |`
  const [head = [], ...body] = t.rows
  const rule = head.map((_, i) => {
    const a = t.align?.[i]
    return a === "left" ? ":--" : a === "center" ? ":-:" : a === "right" ? "--:" : "---"
  })
  const cell = (c: Cell) => inlineMarkdown(c.text, c.marks ?? [], false, true)
  return [line(head.map(cell)), line(rule), ...body.map((r) => line(r.map(cell)))].join("\n")
}

const longestRun = (s: string, c: string) => {
  let best = 0
  let run = 0
  for (const ch of s) {
    run = ch === c ? run + 1 : 0
    best = Math.max(best, run)
  }
  return best
}

const escapeText = (s: string) => s.replace(/([\\`*_[\]<>~|])/g, "\\$1")

type Delim = "bold" | "italic" | "strike" | `link:${string}` | `page:${string}`

// Marks as Markdown: bold, italic, strike, code and links; underline and
// colour drop out; page links become notes: links.
// In a table cell (`cell`), a `|` in code is escaped too, as GFM wants.
export function inlineMarkdown(
  text: string,
  marks: Array<Mark>,
  heading = false,
  cell = false,
): string {
  const chars = cps(text)
  const at = (i: number) => marks.filter((m) => m.from <= i && i < m.to)
  const delimsAt = (i: number): Array<Delim> =>
    at(i).flatMap((m): Array<Delim> => {
      if (m.type === "bold" || m.type === "italic" || m.type === "strike") {
        return /\s/.test(chars[i]!) ? [] : [m.type]
      }
      if (m.type === "link") return [`link:${m.url}`]
      if (m.type === "page") return [`page:${m.page}`]
      return []
    })
  const code = (i: number) => at(i).some((m) => m.type === "code")
  const open = (d: Delim) =>
    d === "bold" ? "**" : d === "italic" ? "*" : d === "strike" ? "~~" : "["
  const close = (d: Delim) => {
    if (d.startsWith("link:")) {
      const url = d.slice(5)
      return /[\s()]/.test(url) ? `](<${url}>)` : `](${url})`
    }
    if (d.startsWith("page:")) return `](notes:${d.slice(5)})`
    return open(d)
  }
  let out = ""
  const stack: Array<Delim> = []
  let start = 0
  let i = 0
  while (i < chars.length) {
    const want = delimsAt(i)
    const cut = stack.findIndex((d) => !want.includes(d))
    if (cut >= 0) while (stack.length > cut) out += close(stack.pop()!)
    const missing = want
      .filter((d) => !stack.includes(d))
      .map((d) => {
        let n = 0
        while (i + n < chars.length && delimsAt(i + n).includes(d)) n++
        return [n, d] as const
      })
      .sort((a, b) => b[0] - a[0])
    for (const [, d] of missing) {
      out += open(d)
      stack.push(d)
    }
    if (code(i)) {
      let j = i
      while (j < chars.length && code(j)) j++
      const span = chars
        .slice(i, j)
        .join("")
        .replace(/\|/g, cell ? "\\|" : "|")
      const fence = "`".repeat(longestRun(span, "`") + 1)
      const pad = span.startsWith("`") || span.endsWith("`") ? " " : ""
      out += `${fence}${pad}${span}${pad}${fence}`
      i = j
      continue
    }
    const c = chars[i]!
    const before = () => chars.slice(start, i).join("")
    const inWord = () => /^[\p{L}\p{N}]{2}$/u.test(`${chars[i - 1] ?? ""}${chars[i + 1] ?? ""}`)
    if (c === "\n") {
      while (stack.length) out += close(stack.pop()!)
      out += "  \n"
      start = i + 1
    } else if (
      (/[\\`*_[\]<~|]/.test(c) && !(c === "_" && inWord())) ||
      (/[#>+=-]/.test(c) && !before().trim()) ||
      (heading && c === "#")
    ) {
      out += `\\${c}`
    } else if ((c === "." || c === ")") && /^\s*\d+$/.test(before())) {
      out += `\\${c}`
    } else {
      out += c
    }
    i++
  }
  while (stack.length) out += close(stack.pop()!)
  return out
}

// ── Converting simple pages ──

export const parseMd = (markdown: string) =>
  fromMarkdown(markdown, {
    extensions: [gfmStrikethrough(), gfmTable(), gfmTaskListItem()],
    mdastExtensions: [
      gfmStrikethroughFromMarkdown(),
      gfmTableFromMarkdown(),
      gfmTaskListItemFromMarkdown(),
    ],
  })

type Draft = { type: string; [key: string]: unknown }

// Inline Markdown as text and marks, or null for content marks can't hold
// (an inline image, raw HTML).
export function inline(nodes: Array<PhrasingContent>): Text | null {
  let text = ""
  const marks: Array<Mark> = []
  const walk = (list: Array<PhrasingContent>, on: Array<Omit<Mark, "from" | "to">>): boolean => {
    for (const n of list) {
      const from = cps(text).length
      const add = () => {
        const to = cps(text).length
        for (const m of on) marks.push({ ...m, from, to } as Mark)
      }
      switch (n.type) {
        case "text":
          text += n.value
          add()
          break
        case "inlineCode":
          text += n.value
          add()
          marks.push({ type: "code", from, to: cps(text).length })
          break
        case "break":
          text += "\n"
          break
        case "strong":
          if (!walk(n.children, [...on, { type: "bold" }])) return false
          break
        case "emphasis":
          if (!walk(n.children, [...on, { type: "italic" }])) return false
          break
        case "delete":
          if (!walk(n.children, [...on, { type: "strike" }])) return false
          break
        case "link": {
          if (n.title) return false
          const mark = n.url.startsWith("notes:")
            ? { type: "page" as const, page: n.url.slice(6) }
            : { type: "link" as const, url: n.url }
          if (!walk(n.children, [...on, mark])) return false
          break
        }
        default:
          return false
      }
    }
    return true
  }
  if (!walk(nodes, [])) return null
  return { text, marks: normalizeMarks(marks, text) }
}

// One simple block's Markdown as rich blocks; what doesn't convert stays a
// `markdown` block holding its text.
export function markdownToBlocks(markdown: string): Array<Draft> {
  const tree = parseMd(markdown)
  const out: Array<Draft> = []
  const source = (n: Nodes) =>
    markdown.slice(n.position?.start.offset ?? 0, n.position?.end.offset ?? markdown.length)
  const asText = (n: { children: Array<PhrasingContent> }) => inline(n.children)
  const list = (n: Extract<RootContent, { type: "list" }>, level: number): Array<Draft> | null => {
    const items: Array<Draft> = []
    for (const item of n.children) {
      // A task item is a to-do; a numbered one has no rich form.
      const task = item.checked === true || item.checked === false
      if (task && n.ordered) return null
      const [first, ...rest] = item.children
      if (first?.type !== "paragraph" || level > 3) return null
      const t = asText(first)
      if (!t) return null
      // Paragraphs under a to-do, before anything else there, are its notes.
      const notes: Array<Text> = []
      while (task && rest[0]?.type === "paragraph") {
        const note = asText(rest.shift() as Extract<RootContent, { type: "paragraph" }>)
        if (!note) return null
        notes.push(note)
      }
      if (task) {
        const more = notes.length > 0 ? { notes: joinText(notes) } : {}
        items.push({ type: "todo", level, checked: item.checked, ...t, ...more } as Draft)
      } else items.push({ type: n.ordered ? "numbered" : "bullet", level, ...t } as Draft)
      for (const child of rest) {
        if (child.type !== "list") return null
        const nested = list(child, level + 1)
        if (!nested) return null
        items.push(...nested)
      }
    }
    return items
  }
  for (const node of tree.children) {
    const raw = { type: "markdown", text: source(node) } as Draft
    switch (node.type) {
      case "paragraph": {
        const [only] = node.children
        if (node.children.length === 1 && only?.type === "image" && only.url.startsWith("att:")) {
          out.push({
            type: "image",
            attachment: only.url.slice(4),
            caption: only.alt ?? "",
          } as Draft)
          break
        }
        const t = asText(node)
        out.push(t ? ({ type: "paragraph", ...t } as Draft) : raw)
        break
      }
      case "heading": {
        const t = asText(node)
        out.push(t ? ({ type: "heading", level: node.depth, ...t } as Draft) : raw)
        break
      }
      case "list": {
        if (node.ordered && (node.start ?? 1) !== 1) {
          out.push(raw)
          break
        }
        const items = list(node, 0)
        out.push(...(items ?? [raw]))
        break
      }
      case "blockquote": {
        const quotes = node.children.map((c) => (c.type === "paragraph" ? asText(c) : null))
        if (quotes.every((q) => q !== null)) {
          for (const q of quotes) out.push({ type: "quote", ...q! } as Draft)
        } else out.push(raw)
        break
      }
      case "code":
        out.push({ type: "code", lang: node.lang ?? undefined, text: node.value } as Draft)
        break
      case "thematicBreak":
        out.push({ type: "rule" } as Draft)
        break
      case "table": {
        const rows = node.children.map((r) => r.children.map((c) => asText(c)))
        if (rows.every((r) => r.every((c) => c !== null))) {
          out.push({ type: "table", align: node.align ?? [], rows } as Draft)
        } else out.push(raw)
        break
      }
      default:
        out.push(raw)
    }
  }
  return out
}

// A simple page as a rich page: each block's first rich block keeps its ID.
export function toRich(page: Page): RichPage {
  const taken = new Set(page.blocks.map((b) => b.id))
  const blocks: Array<RichBlock> = []
  for (const b of page.blocks) {
    markdownToBlocks(b.text).forEach((draft, i) => {
      const id = i === 0 ? b.id : newBlockId(taken)
      taken.add(id)
      blocks.push(normalizeBlock({ ...draft, id, rev: 1 } as RichBlock))
    })
  }
  return {
    format: "rich",
    version: 1,
    id: page.id,
    title: page.title,
    tags: page.tags,
    extra: page.extra,
    blocks,
  }
}

// New rich blocks from Markdown, with IDs no block in `taken` has.
export function blocksFromMarkdown(markdown: string, taken: Set<string>): Array<RichBlock> {
  return markdownToBlocks(markdown).map((draft) => {
    const id = newBlockId(taken)
    taken.add(id)
    return normalizeBlock({ ...draft, id, rev: 1 } as RichBlock)
  })
}

// What converting to simple would lose, by kind.
export function losses(page: RichPage): Array<string> {
  const lost = new Set<string>()
  for (const b of page.blocks) {
    const cells = b.type === "table" ? (b as { rows: Array<Array<Cell>> }).rows.flat() : []
    const { notes } = b as { notes?: Text }
    const texts = [b as { marks?: Array<Mark> }, ...cells, ...(notes ? [notes] : [])]
    for (const m of texts.flatMap((t) => t.marks ?? [])) {
      if (m.type === "underline") lost.add("underline")
      if (m.type === "color") lost.add("text colour")
    }
    if (b.type === "image" && (b as { width?: number }).width) lost.add("image widths")
    if (b.type === "table" && (b as { widths?: Array<number> }).widths) lost.add("table widths")
    if (
      !TEXT_TYPES.has(b.type) &&
      !["code", "rule", "image", "table", "markdown"].includes(b.type)
    ) {
      lost.add(`${b.type} blocks`)
    }
  }
  return [...lost]
}

// A rich page as a simple page, with its Markdown as blocks.
export function toSimple(page: RichPage): Page {
  return {
    id: page.id,
    title: page.title,
    tags: page.tags,
    extra: page.extra,
    blocks: richMarkdownBlocks(page),
  }
}
