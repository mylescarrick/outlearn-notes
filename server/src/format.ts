import { parse as parseYaml, stringify as stringifyYaml } from "yaml"

// The page format: Markdown with frontmatter and a block-ID marker before
// each top-level block. spec/page-format.md is the contract; spec/fixtures
// holds the shared test inputs.

export type Block = { id: string; text: string }

export type Page = {
  id: string
  title: string
  tags: Array<string>
  // Other frontmatter keys, kept in their original order.
  extra: Record<string, unknown>
  blocks: Array<Block>
}

const MARKER = /^<!-- b:([a-z0-9]{4,12}) -->$/
const FENCE = /^(`{3,}|~{3,})/
const HEADING = /^#{1,6}(\s|$)/
const LIST_ITEM = /^(\s{0,3})([-*+]|\d{1,9}[.)])(\s|$)/
const BREAK = /^ {0,3}([-*_])( *\1){2,} *$/

export const SLUG = /^[a-z0-9]+(-[a-z0-9]+)*$/

// A page path's last part, made from a title.
export const slugOf = (title: string, fallback: string) =>
  title
    .normalize("NFKD")
    .replace(/\p{M}/gu, "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .slice(0, 60)
    .replace(/^-|-$/g, "") || fallback

export class FormatError extends Error {}

const alphabet = "abcdefghijklmnopqrstuvwxyz0123456789"
export const randomId = (length: number) => {
  const bytes = crypto.getRandomValues(new Uint8Array(length))
  return [...bytes].map((b) => alphabet[b % 36]).join("")
}
export const newPageId = () => `pg_${randomId(8)}`
const hex = "0123456789abcdef"
export const newBlockId = (taken: Set<string>) => {
  for (;;) {
    const bytes = crypto.getRandomValues(new Uint8Array(4))
    const id = [...bytes].map((b) => hex[b % 16]).join("")
    if (!taken.has(id)) return id
  }
}

// Splits Markdown without markers into top-level blocks.
export function splitBlocks(markdown: string): Array<string> {
  const lines = markdown.replace(/\r\n/g, "\n").split("\n")
  const blocks: Array<string> = []
  let i = 0
  const blank = (line: string | undefined) => line === undefined || line.trim() === ""
  while (i < lines.length) {
    const line = lines[i]!
    if (blank(line)) {
      i++
      continue
    }
    const start = i
    const fence = FENCE.exec(line)
    if (fence) {
      const close = new RegExp(`^${fence[1]![0] === "`" ? "`" : "~"}{${fence[1]!.length},}\\s*$`)
      i++
      while (i < lines.length && !close.test(lines[i]!)) i++
      i = Math.min(i + 1, lines.length)
    } else if (HEADING.test(line) || BREAK.test(line)) {
      i++
    } else if (LIST_ITEM.test(line)) {
      i++
      for (;;) {
        while (i < lines.length && !blank(lines[i])) i++
        let next = i
        while (next < lines.length && blank(lines[next])) next++
        if (next < lines.length && (LIST_ITEM.test(lines[next]!) || /^\s/.test(lines[next]!))) {
          i = next
          continue
        }
        break
      }
    } else {
      i++
      while (i < lines.length && !blank(lines[i])) {
        const l = lines[i]!
        // A heading or fence interrupts a paragraph.
        if (HEADING.test(l) || FENCE.test(l)) break
        i++
      }
    }
    blocks.push(trimBlank(lines.slice(start, i)).join("\n"))
  }
  return blocks.filter((b) => b !== "")
}

const trimBlank = (lines: Array<string>) => {
  let a = 0
  let b = lines.length
  while (a < b && lines[a]!.trim() === "") a++
  while (b > a && lines[b - 1]!.trim() === "") b--
  return lines.slice(a, b)
}

// Gives every block without an ID (or with a taken one) a new ID.
export function assignIds(blocks: Array<{ id: string | null; text: string }>): Array<Block> {
  const taken = new Set<string>()
  for (const b of blocks) if (b.id) taken.add(b.id)
  const seen = new Set<string>()
  return blocks.map((b) => {
    let id = b.id
    if (!id || seen.has(id)) {
      id = newBlockId(taken)
      taken.add(id)
    }
    seen.add(id)
    return { id, text: b.text }
  })
}

// Reads a page file into frontmatter and blocks; blocks that had no ID have
// `id: null`. `parsePage` assigns those.
export function readPage(source: string) {
  const text = source.replace(/\r\n/g, "\n")
  const lines = text.split("\n")
  if (lines[0] !== "---") throw new FormatError("page has no frontmatter")
  const end = lines.indexOf("---", 1)
  if (end < 0) throw new FormatError("frontmatter is not closed")
  const data: unknown = parseYaml(lines.slice(1, end).join("\n")) ?? {}
  if (typeof data !== "object" || data === null || Array.isArray(data)) {
    throw new FormatError("frontmatter is not a mapping")
  }
  const { id, title, tags, ...extra } = data as Record<string, unknown>
  if (typeof id !== "string" || !/^pg_[a-z0-9]{8}$/.test(id)) {
    throw new FormatError("frontmatter id is missing or malformed")
  }
  if (typeof title !== "string") throw new FormatError("frontmatter title is missing")
  if (tags !== undefined && !(Array.isArray(tags) && tags.every((t) => typeof t === "string"))) {
    throw new FormatError("frontmatter tags must be a list of strings")
  }

  const blocks: Array<{ id: string | null; text: string }> = []
  let current: { id: string | null; lines: Array<string> } = { id: null, lines: [] }
  const flush = () => {
    if (current.id === null) {
      for (const b of splitBlocks(current.lines.join("\n"))) blocks.push({ id: null, text: b })
    } else {
      const body = trimBlank(current.lines).join("\n")
      if (body !== "") blocks.push({ id: current.id, text: body })
    }
  }
  let fence: RegExp | null = null
  for (const line of lines.slice(end + 1)) {
    if (fence) {
      if (fence.test(line)) fence = null
    } else {
      const f = FENCE.exec(line)
      if (f) {
        fence = new RegExp(`^${f[1]![0] === "`" ? "`" : "~"}{${f[1]!.length},}\\s*$`)
      } else {
        const m = MARKER.exec(line)
        if (m) {
          flush()
          current = { id: m[1]!, lines: [] }
          continue
        }
      }
    }
    current.lines.push(line)
  }
  flush()
  // Duplicate IDs: the later block gets a new ID.
  const seen = new Set<string>()
  for (const b of blocks) {
    if (b.id && seen.has(b.id)) b.id = null
    else if (b.id) seen.add(b.id)
  }
  return { id, title, tags: (tags as Array<string> | undefined) ?? [], extra, blocks }
}

export function parsePage(source: string): Page {
  const read = readPage(source)
  return { ...read, blocks: assignIds(read.blocks) }
}

const yamlScalar = (value: unknown) => stringifyYaml(value, { lineWidth: 0 }).trimEnd()

export function writePage(page: Page): string {
  const front = [`id: ${page.id}`, `title: ${yamlScalar(page.title)}`]
  if (page.tags.length > 0) {
    front.push(`tags: [${page.tags.map((t) => yamlFlowItem(t)).join(", ")}]`)
  }
  for (const [key, value] of Object.entries(page.extra)) {
    front.push(stringifyYaml({ [key]: value }, { lineWidth: 0 }).trimEnd())
  }
  const head = `---\n${front.join("\n")}\n---\n`
  if (page.blocks.length === 0) return `${head}\n`
  return `${head}\n${page.blocks.map((b) => `<!-- b:${b.id} -->\n${b.text}\n`).join("\n")}`
}

// A tag inside [ ]: plain when it reads back as the same string and has no
// flow indicators, otherwise double-quoted.
const yamlFlowItem = (tag: string) => {
  if (/^[^\s,[\]{}#&*!|>'"%@`:-][^,[\]{}#]*$/.test(tag) && !/\s$/.test(tag)) {
    try {
      const back = parseYaml(`[${tag}]`) as unknown
      if (Array.isArray(back) && back.length === 1 && back[0] === tag) return tag
    } catch {}
  }
  return JSON.stringify(tag)
}

// The page's text without frontmatter and markers, for search and for
// clients that want plain Markdown.
export const pageMarkdown = (page: Page) => page.blocks.map((b) => b.text).join("\n\n")
