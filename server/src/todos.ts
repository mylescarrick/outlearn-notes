import type { Nodes } from "mdast"
import { type Block, newBlockId, type Page } from "./format"
import { inline, type Mark, parseMd, richMarkdown, type RichBlock, type RichPage } from "./rich"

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

// The task items in a block's Markdown, with the offset of each one's tick.
function taskItems(markdown: string) {
  const items: Array<Omit<Todo, "id"> & { tick: number }> = []
  // Most blocks have none; don't parse those.
  if (!/\[[\sxX]\]/.test(markdown)) return items
  const walk = (node: Nodes, level: number) => {
    if (node.type === "listItem" && typeof node.checked === "boolean") {
      const start = node.position!.start.offset!
      const first = node.children[0]
      if (first?.type === "paragraph") {
        const source = markdown.slice(first.position!.start.offset, first.position!.end.offset)
        items.push({
          ...(inline(first.children) ?? { text: source.trim() }),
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
      return taskItems(markdown).map(({ tick: _tick, marks, ...t }, i) => ({
        id: `${b.id}.${i}`,
        ...t,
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
