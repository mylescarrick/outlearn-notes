import type { Nodes } from "mdast"
import { type Block, newBlockId, type Page } from "./format"
import {
  inline,
  inlineMarkdown,
  type Mark,
  normalizeBlock,
  parseMd,
  richMarkdown,
  type RichBlock,
  type RichPage,
} from "./rich"

// The to-dos on a page. Pages are the only place they're stored: a rich
// page's are `todo` blocks, a simple page's are Markdown task items.

// `id` is the block's ID for a `todo` block, and `<block>.<n>` for the nth
// task item (from 0) in a block of Markdown.
export type Todo = {
  id: string
  text: string
  marks?: Array<Mark>
  level: number
  checked: boolean
}

type AnyPage = Page | RichPage
type AnyBlock = Block | RichBlock

const isTodo = (b: AnyBlock): b is RichBlock & { type: "todo"; text: string } =>
  "type" in b && b.type === "todo"

// The Markdown a block holds: all of a simple block, or a rich page's
// `markdown` block (where a numbered task item stays).
const markdownIn = (b: AnyBlock) =>
  !("type" in b) || b.type === "markdown" ? String(b.text) : null

// A task item in Markdown: the offset of its tick, and where the item, its
// words and what's nested under it are.
type TaskItem = Omit<Todo, "id"> & {
  tick: number
  // Whether `text` is the words' Markdown, for what marks can't hold.
  raw: boolean
  words: [number, number]
  item: [number, number]
  // The item's column, and how much deeper what's under it sits.
  column: number
  indent: number
}

// The task items in a block's Markdown.
function taskItems(markdown: string) {
  const items: Array<TaskItem> = []
  // Most blocks have none; don't parse those.
  if (!/\[[\sxX]\]/.test(markdown)) return items
  const walk = (node: Nodes, level: number) => {
    if (node.type === "listItem" && typeof node.checked === "boolean") {
      const start = node.position!.start.offset!
      const first = node.children[0]
      if (first?.type === "paragraph") {
        const words: [number, number] = [first.position!.start.offset!, first.position!.end.offset!]
        const formatted = inline(first.children)
        const column = node.position!.start.column - 1
        const under = node.children[1]?.position!.start.column
        items.push({
          ...(formatted ?? { text: markdown.slice(...words).trim() }),
          raw: !formatted,
          words,
          item: [start, node.position!.end.offset!],
          column,
          indent: under === undefined ? 0 : Math.max(0, under - 1 - column),
          level,
          checked: node.checked,
          tick: markdown.indexOf("[", start) + 1,
        })
      }
    }
    if ("children" in node) {
      for (const child of node.children) walk(child, node.type === "listItem" ? level + 1 : level)
    }
  }
  walk(parseMd(markdown), 0)
  return items
}

export function todosOf(page: AnyPage): Array<Todo> {
  return (page.blocks as Array<AnyBlock>).flatMap((b): Array<Todo> => {
    const markdown = markdownIn(b)
    if (markdown !== null) {
      return taskItems(markdown).map(({ text, marks, level, checked }, i) => ({
        id: `${b.id}.${i}`,
        text,
        level,
        checked,
        ...(marks?.length ? { marks } : {}),
      }))
    }
    if (!isTodo(b)) return []
    const { marks, level, checked } = b as {
      marks?: Array<Mark>
      level?: number
      checked?: boolean
    }
    return [
      {
        id: b.id,
        text: b.text,
        ...(marks ? { marks } : {}),
        level: level ?? 0,
        checked: !!checked,
      },
    ]
  })
}

// Ticks or unticks a to-do from `todosOf`.
export function checkTodo(page: AnyPage, id: string, checked: boolean) {
  const [blockId, n] = id.split(".")
  const block = (page.blocks as Array<AnyBlock>).find((b) => b.id === blockId)!
  if (isTodo(block)) {
    Object.assign(block, { checked })
  } else {
    const text = markdownIn(block)!
    const { tick } = taskItems(text)[Number(n)]!
    Object.assign(block, {
      text: text.slice(0, tick) + (checked ? "x" : " ") + text.slice(tick + 1),
    })
  }
  if ("rev" in block) block.rev++
}

// Marks moved to fit reworded text: formatting stays on the words that stay.
function moveMarks(marks: Array<Mark>, before: string, after: string): Array<Mark> {
  const [a, b] = [Array.from(before), Array.from(after)]
  const most = Math.min(a.length, b.length)
  let head = 0
  while (head < most && a[head] === b[head]) head++
  let same = 0
  while (same < most - head && a[a.length - 1 - same] === b[b.length - 1 - same]) same++
  const tail = a.length - same
  const shift = b.length - a.length
  return marks.flatMap((m) => {
    // Over just the words replaced, it goes on the new ones.
    const over = m.from === head && m.to === tail
    const from = m.from < head || over ? m.from : m.from >= tail ? m.from + shift : null
    const to = m.to <= head ? m.to : m.to >= tail ? m.to + shift : null
    if (from !== null && to !== null) return [{ ...m, from, to }]
    if (from !== null) return from < head ? [{ ...m, from, to: head }] : []
    if (to !== null && m.to > tail) return [{ ...m, from: tail + shift, to }]
    // Inside what changed: it follows its words, if they're still there.
    const words = a.slice(m.from, m.to).join("")
    const middle = b.slice(head, tail + shift).join("")
    const at = middle.indexOf(words)
    if (at < 0) return []
    const start = head + Array.from(middle.slice(0, at)).length
    return [{ ...m, from: start, to: start + m.to - m.from }]
  })
}

// Changes the words of a to-do from `todosOf`.
export function rewordTodo(page: AnyPage, id: string, words: string) {
  const [blockId, n] = id.split(".")
  const blocks = page.blocks as Array<AnyBlock>
  const at = blocks.findIndex((b) => b.id === blockId)
  const block = blocks[at]!
  if (isTodo(block)) {
    const marks = moveMarks((block as { marks?: Array<Mark> }).marks ?? [], block.text, words)
    blocks[at] = normalizeBlock({ ...block, text: words, marks, rev: block.rev + 1 })
    return
  }
  const text = markdownIn(block)!
  const item = taskItems(text)[Number(n)]!
  const next = item.raw
    ? words
    : inlineMarkdown(words, moveMarks(item.marks ?? [], item.text, words))
  Object.assign(block, { text: text.slice(0, item.words[0]) + next + text.slice(item.words[1]) })
  if ("rev" in block) block.rev++
}

// Deletes a to-do from `todosOf`. What's nested under it stays, a level up.
export function removeTodo(page: AnyPage, id: string) {
  const [blockId, n] = id.split(".")
  const blocks = page.blocks as Array<AnyBlock>
  const at = blocks.findIndex((b) => b.id === blockId)
  const block = blocks[at]!
  if (isTodo(block)) {
    const level = (block as { level?: number }).level ?? 0
    blocks.splice(at, 1)
    for (let i = at; i < blocks.length; i++) {
      const under = blocks[i] as RichBlock & { level?: number }
      if (!["bullet", "numbered", "todo"].includes(under.type) || (under.level ?? 0) <= level) break
      blocks[i] = normalizeBlock({ ...under, level: under.level! - 1, rev: under.rev + 1 })
    }
    return
  }
  const text = markdownIn(block)!
  const { item, words, column, indent } = taskItems(text)[Number(n)]!
  const line = text.lastIndexOf("\n", item[0] - 1) + 1
  const alone = /^[\s>]*$/.test(text.slice(line, item[0]))
  const head = text.slice(0, alone ? line : item[0])
  const under = text
    .slice(words[1], item[1])
    .split("\n")
    .slice(1)
    .map((l) => l.slice(0, column) + l.slice(column).replace(new RegExp(`^\\s{0,${indent}}`), ""))
    .join("\n")
  const tail = text.slice(item[1])
  const left = (head + under + (under ? tail : tail.replace(/^\n/, "")))
    .replace(/^(\s*\n)+/, "")
    .trimEnd()
  if (/^[\s>]*$/.test(left)) {
    blocks.splice(at, 1)
    return
  }
  Object.assign(block, { text: left })
  if ("rev" in block) block.rev++
}

// Adds a to-do after the page's last one (and what's nested under it), or
// at the end of a page without any.
export function addTodo(page: AnyPage, text: string, id?: string) {
  const blocks = page.blocks as Array<AnyBlock>
  const block = {
    id: id ?? newBlockId(new Set(blocks.map((b) => b.id))),
    rev: 1,
    type: "todo",
    text,
  } as RichBlock
  const last = blocks.findLastIndex((b) => isTodo(b) || taskItems(markdownIn(b) ?? "").length > 0)
  let at = last < 0 ? blocks.length : last + 1
  while (last >= 0 && ((blocks[at] as { level?: number } | undefined)?.level ?? 0) > 0) {
    if (!["bullet", "numbered"].includes((blocks[at] as RichBlock).type)) break
    at++
  }
  const rich = "format" in page
  blocks.splice(at, 0, rich ? block : { id: block.id, text: markdownOf(block) })
  return block.id
}

const markdownOf = (block: RichBlock) => richMarkdown({ blocks: [block] } as unknown as RichPage)
