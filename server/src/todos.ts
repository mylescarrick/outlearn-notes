import type { Nodes } from "mdast"
import { type Block, FormatError, newBlockId, type Page } from "./format"
import {
  inline,
  inlineMarkdown,
  joinText,
  LIST_TYPES,
  type Mark,
  normalizeBlock,
  parseMd,
  richMarkdown,
  type RichBlock,
  type RichPage,
  type Text,
} from "./rich"

// The to-dos on a page. Pages are the only place they're stored: a rich
// page's are `todo` blocks, a simple page's are Markdown task items.

// `id` is the block's ID for a `todo` block, and `<block>.<n>` for the nth
// task item (from 0) in a block of Markdown. `parent` is the to-do it's under.
export type Todo = {
  id: string
  text: string
  marks?: Array<Mark>
  level: number
  checked: boolean
  notes?: Text
  parent?: string
}

type AnyPage = Page | RichPage
type AnyBlock = Block | RichBlock
type TodoBlock = RichBlock & {
  type: "todo"
  text: string
  marks?: Array<Mark>
  level?: number
  checked?: boolean
  notes?: Text
}

const TOO_DEEP = "To-dos nest four deep at most."

const isTodo = (b: AnyBlock): b is TodoBlock => "type" in b && b.type === "todo"
const isItem = (b: AnyBlock | undefined): b is RichBlock & { level?: number } =>
  !!b && "type" in b && LIST_TYPES.has(b.type)
const levelOf = (b: AnyBlock) => (b as { level?: number }).level ?? 0

// The Markdown a block holds: all of a simple block, or a rich page's
// `markdown` block (where a numbered task item stays).
const markdownIn = (b: AnyBlock) =>
  !("type" in b) || b.type === "markdown" ? String(b.text) : null

// A task item in Markdown: the offset of its tick, and where the item, its
// words and what's nested under it are.
type TaskItem = Omit<Todo, "id" | "parent"> & {
  // The place among the block's items of the one it's under.
  parent: number | undefined
  tick: number
  // Whether `text` is the words' Markdown, for what marks can't hold.
  raw: boolean
  words: [number, number]
  // Where its notes end, or its words when it has none.
  own: number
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
  const walk = (node: Nodes, level: number, parent: number | undefined) => {
    if (node.type === "listItem" && typeof node.checked === "boolean") {
      const start = node.position!.start.offset!
      const [first, ...rest] = node.children
      if (first?.type === "paragraph") {
        const words: [number, number] = [first.position!.start.offset!, first.position!.end.offset!]
        const formatted = inline(first.children)
        const column = node.position!.start.column - 1
        const after = rest.findIndex((n) => n.type !== "paragraph")
        const notes = after < 0 ? rest : rest.slice(0, after)
        const under = rest[after]?.position!.start.column
        const parts = notes.map((n) => (n.type === "paragraph" ? inline(n.children) : null))
        const last = notes.at(-1)
        items.push({
          ...(formatted ?? { text: markdown.slice(...words).trim() }),
          ...(parts.length > 0
            ? {
                notes: parts.every((p) => p !== null)
                  ? joinText(parts)
                  : { text: notes.map((n) => markdown.slice(...range(n))).join("\n\n") },
              }
            : {}),
          raw: !formatted,
          words,
          own: last ? last.position!.end.offset! : words[1],
          item: [start, node.position!.end.offset!],
          column,
          indent: under === undefined ? 0 : Math.max(0, under - 1 - column),
          level,
          parent,
          checked: node.checked,
          tick: markdown.indexOf("[", start) + 1,
        })
        parent = items.length - 1
      }
    }
    if ("children" in node) {
      for (const child of node.children) {
        walk(child, node.type === "listItem" ? level + 1 : level, parent)
      }
    }
  }
  walk(parseMd(markdown), 0, undefined)
  return items
}

const range = (n: Nodes): [number, number] => [n.position!.start.offset!, n.position!.end.offset!]

export function todosOf(page: AnyPage): Array<Todo> {
  // The list items the next block could be under, with the to-do each is or
  // is under.
  let above: Array<{ level: number; todo: string | undefined }> = []
  return (page.blocks as Array<AnyBlock>).flatMap((b): Array<Todo> => {
    const markdown = markdownIn(b)
    if (markdown !== null) {
      above = []
      return taskItems(markdown).map(({ text, marks, level, checked, notes, parent }, i) => ({
        id: `${b.id}.${i}`,
        text,
        level,
        checked,
        ...(marks?.length ? { marks } : {}),
        ...(notes ? { notes: notes.marks?.length ? notes : { text: notes.text } } : {}),
        ...(parent === undefined ? {} : { parent: `${b.id}.${parent}` }),
      }))
    }
    if (!isItem(b)) {
      above = []
      return []
    }
    const level = levelOf(b)
    above = above.filter((a) => a.level < level)
    const parent = above.at(-1)?.todo
    above.push({ level, todo: isTodo(b) ? b.id : parent })
    if (!isTodo(b)) return []
    return [
      {
        id: b.id,
        text: b.text,
        ...(b.marks ? { marks: b.marks } : {}),
        level,
        checked: !!b.checked,
        ...(b.notes ? { notes: b.notes } : {}),
        ...(parent === undefined ? {} : { parent }),
      },
    ]
  })
}

// The to-dos under one, at any depth, in page order.
export function todosUnder(todos: Array<Todo>, id: string) {
  const over = new Set([id])
  return todos.filter((t) => t.parent !== undefined && over.has(t.parent) && over.add(t.id))
}

// The open to-dos, and the finished ones they're under.
export function openTodos(todos: Array<Todo>) {
  const shown = new Set<string>()
  for (const t of todos.toReversed()) {
    if ((!t.checked || shown.has(t.id)) && shown.add(t.id) && t.parent) shown.add(t.parent)
  }
  return todos.filter((t) => shown.has(t.id))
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

// Changes the words of a to-do from `todosOf`. Without `marks`, the
// formatting stays on the words that stay.
export function rewordTodo(page: AnyPage, id: string, words: string, marks?: Array<Mark>) {
  const [blockId, n] = id.split(".")
  const blocks = page.blocks as Array<AnyBlock>
  const at = blocks.findIndex((b) => b.id === blockId)
  const block = blocks[at]!
  if (isTodo(block)) {
    const next = marks ?? moveMarks(block.marks ?? [], block.text, words)
    blocks[at] = normalizeBlock({ ...block, text: words, marks: next, rev: block.rev + 1 })
    return
  }
  const text = markdownIn(block)!
  const item = taskItems(text)[Number(n)]!
  const next =
    item.raw && !marks
      ? words
      : inlineMarkdown(words, marks ?? moveMarks(item.marks ?? [], item.text, words))
  Object.assign(block, { text: text.slice(0, item.words[0]) + next + text.slice(item.words[1]) })
  if ("rev" in block) block.rev++
}

// Deletes a to-do from `todosOf`, with its notes. What's nested under it
// stays, a level up.
export function removeTodo(page: AnyPage, id: string) {
  const [blockId, n] = id.split(".")
  const blocks = page.blocks as Array<AnyBlock>
  const at = blocks.findIndex((b) => b.id === blockId)
  const block = blocks[at]!
  if (isTodo(block)) {
    const end = endOf(blocks, at)
    for (let i = at + 1; i < end; i++) shift(blocks, i, -1)
    blocks.splice(at, 1)
    return
  }
  const text = markdownIn(block)!
  const { item, own, column, indent } = taskItems(text)[Number(n)]!
  const line = text.lastIndexOf("\n", item[0] - 1) + 1
  const alone = /^[\s>]*$/.test(text.slice(line, item[0]))
  const head = text.slice(0, alone ? line : item[0])
  const under = text
    .slice(own, item[1])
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

// Where what's under the list item at `at` ends.
function endOf(blocks: Array<AnyBlock>, at: number) {
  const level = levelOf(blocks[at]!)
  let end = at + 1
  while (isItem(blocks[end]) && levelOf(blocks[end]!) > level) end++
  return end
}

function shift(blocks: Array<AnyBlock>, at: number, by: number) {
  const block = blocks[at] as RichBlock
  blocks[at] = normalizeBlock({ ...block, level: levelOf(block) + by, rev: block.rev + 1 })
}

// A rich page's to-do block. One in a numbered or quoted list, or nested too
// deep, is still Markdown, which can't be nested or given notes here.
function todoBlock(page: RichPage, id: string) {
  const at = page.blocks.findIndex((b) => b.id === id)
  const block = page.blocks[at]
  if (!block || !isTodo(block)) {
    throw new FormatError("This to-do is in a list kept as Markdown, so edit it on its page.")
  }
  return { at, block }
}

// Moves a to-do, with what's under it, to a level, or as near as its place in
// the list allows. Whether it moved.
export function levelTodo(page: RichPage, id: string, level: number) {
  const { at, block } = todoBlock(page, id)
  const end = endOf(page.blocks, at)
  const own = levelOf(block)
  const before = page.blocks[at - 1]
  const most = isItem(before) ? levelOf(before) + 1 : 0
  const deepest = Math.max(...page.blocks.slice(at, end).map(levelOf)) - own
  const by = Math.max(0, Math.min(level, most, 3 - deepest)) - own
  for (let i = at; by !== 0 && i < end; i++) shift(page.blocks, i, by)
  return by !== 0
}

// Moves a to-do, with what's under it, to be last under another, or out of the
// ones it's under, after them.
export function moveTodo(page: RichPage, id: string, parent: string | null) {
  const { blocks } = page
  const { at } = todoBlock(page, id)
  const end = endOf(blocks, at)
  const over = parent === null ? null : todoBlock(page, parent)
  if (over && over.at >= at && over.at < end) {
    throw new FormatError("A to-do can't go under itself.")
  }
  const by = (over ? levelOf(over.block) + 1 : 0) - levelOf(blocks[at]!)
  if (Math.max(...blocks.slice(at, end).map(levelOf)) + by > 3) throw new FormatError(TOO_DEEP)
  let top = at
  while (levelOf(blocks[top]!) > 0 && isItem(blocks[top - 1])) top--
  const beside = over?.block.id ?? blocks[top]!.id
  for (let i = at; by !== 0 && i < end; i++) shift(blocks, i, by)
  const moved = blocks.splice(at, end - at)
  const next = blocks.findIndex((b) => b.id === beside)
  blocks.splice(next < 0 ? at : endOf(blocks, next), 0, ...moved)
}

// Sets a to-do's notes. `expect` is what they said when they were read: when
// they say something else by now, both are kept, the new below. Whether they
// changed.
export function noteTodo(page: RichPage, id: string, notes: Text | null, expect: string) {
  const { at, block } = todoBlock(page, id)
  const now = block.notes
  const set = (next: Text | null) => {
    const changed = normalizeBlock({ ...block, notes: next, rev: block.rev + 1 }) as TodoBlock
    if (JSON.stringify(changed.notes) === JSON.stringify(now)) return false
    page.blocks[at] = changed
    return true
  }
  const text = notes?.text.trimEnd() ?? ""
  if (!now || now.text === expect || now.text === text) return set(notes)
  // Nothing to add, or it was added already by a request whose answer was lost.
  if (!notes || !text || now.text.endsWith(`\n\n${text}`)) return false
  return set(joinText([now, notes]))
}

export type NewTodo = {
  text: string
  marks?: Array<Mark>
  notes?: Text
  // The to-do on the page to put it under.
  parent?: string
}

// Adds a to-do: last under its parent, or else after the page's last one (and
// what's nested under it), or at the end of a page without any. Only a rich
// page takes a parent or notes.
export function addTodo(page: AnyPage, { parent, ...input }: NewTodo, id?: string) {
  const blocks = page.blocks as Array<AnyBlock>
  const block = normalizeBlock({
    id: id ?? newBlockId(new Set(blocks.map((b) => b.id))),
    rev: 1,
    type: "todo",
    ...input,
  } as RichBlock)
  if (parent !== undefined) {
    const over = todoBlock(page as RichPage, parent)
    const level = levelOf(over.block) + 1
    if (level > 3) throw new FormatError(TOO_DEEP)
    blocks.splice(endOf(blocks, over.at), 0, normalizeBlock({ ...block, level } as RichBlock))
    return block.id
  }
  const last = blocks.findLastIndex((b) => isTodo(b) || taskItems(markdownIn(b) ?? "").length > 0)
  let at = last < 0 ? blocks.length : last + 1
  while (last >= 0 && levelOf(blocks[at] ?? { id: "", text: "" }) > 0) {
    if (!["bullet", "numbered"].includes((blocks[at] as RichBlock).type)) break
    at++
  }
  const rich = "format" in page
  blocks.splice(at, 0, rich ? block : { id: block.id, text: markdownOf(block) })
  return block.id
}

const markdownOf = (block: RichBlock) => richMarkdown({ blocks: [block] } as unknown as RichPage)
