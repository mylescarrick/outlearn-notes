import { expect, test } from "bun:test"
import type { Page } from "../src/format"
import { richMarkdown, toRich } from "../src/rich"
import { addTodo, checkTodo, removeTodo, rewordTodo, todosOf } from "../src/todos"

const page = (...texts: Array<string>): Page => ({
  id: "pg_aaaaaaaa",
  title: "T",
  tags: [],
  extra: {},
  blocks: texts.map((text, i) => ({ id: `blk${i}`, text })),
})

const LIST = "- [ ] same\n  - plain\n    - [x] nested **bold**\n- [ ] same\n\n1. [ ] numbered"

test("Markdown task items: found in order, but not in code or text", () => {
  const p = page("```\n- [ ] code\n```", "See [x] here", LIST, "> * [X] quoted ![i](att:at_1)")
  expect(todosOf(p)).toEqual([
    { id: "blk2.0", text: "same", level: 0, checked: false },
    {
      id: "blk2.1",
      text: "nested bold",
      marks: [{ from: 7, to: 11, type: "bold" }],
      level: 2,
      checked: true,
    },
    { id: "blk2.2", text: "same", level: 0, checked: false },
    { id: "blk2.3", text: "numbered", level: 0, checked: false },
    { id: "blk3.0", text: "quoted ![i](att:at_1)", level: 0, checked: true },
  ])
})

test("ticking a Markdown task item changes that item's box and nothing else", () => {
  const p = page(LIST)
  checkTodo(p, "blk0.2", true)
  checkTodo(p, "blk0.1", false)
  expect(p.blocks[0]!.text).toBe(
    "- [ ] same\n  - plain\n    - [ ] nested **bold**\n- [x] same\n\n1. [ ] numbered",
  )
})

test("a new to-do goes after the last one and what's nested under it", () => {
  const p = toRich(page("Intro", "- [x] a\n   - detail\n- after", "End"))
  addTodo(p, "b", "aaaabbbbcccc")
  expect(richMarkdown(p)).toBe("Intro\n\n- [x] a\n   - detail\n- [ ] b\n- after\n\nEnd")
  const none = toRich(page("Intro", "- bullet", "End"))
  addTodo(none, "b")
  expect(richMarkdown(none)).toBe("Intro\n\n- bullet\n\nEnd\n\n- [ ] b")
})

test("a new to-do reads back as typed on a simple page", () => {
  for (const text of [
    "*not* [a](b) `x` <b>",
    "1. first",
    "# 5 | 6",
    "[ ] boxes",
    "- dash",
    "a_b~c",
  ]) {
    const p = page("- [ ] first", "End")
    const id = addTodo(p, text, "aaaabbbbcccc")
    expect(p.blocks.map((b) => b.id)).toEqual(["blk0", id, "blk1"])
    expect(todosOf(p)[1]).toEqual({ id: `${id}.0`, text, level: 0, checked: false })
  }
})

test("rewording keeps the formatting of the words that stay", () => {
  const source = "- [ ] Ring **the nursery** about [soil](https://a.b)\n  - [x] other"
  for (const p of [page(source), toRich(page(source))]) {
    const id = todosOf(p)[0]!.id
    rewordTodo(p, id, "Please ring **the nursery about soil")
    expect(todosOf(p)[0]).toMatchObject({ id, text: "Please ring **the nursery about soil" })
    rewordTodo(p, id, "Ring the big nursery about soil today")
    const [first, second] = todosOf(p)
    expect(first!.text).toBe("Ring the big nursery about soil today")
    expect(first!.marks).toContainEqual({ from: 27, to: 31, type: "link", url: "https://a.b" })
    expect(second).toMatchObject({ text: "other", level: 1, checked: true })
  }
  // One word swapped inside bold stays bold; words put before it don't become so.
  const p = page("1. [x] a **bold** b")
  rewordTodo(p, "blk0.0", "a brave b")
  expect(p.blocks[0]!.text).toBe("1. [x] a **brave** b")
  rewordTodo(p, "blk0.0", "a very brave b")
  expect(p.blocks[0]!.text).toBe("1. [x] a very **brave** b")
  // What marks can't hold is edited as its Markdown.
  const image = page("- [ ] see ![i](att:at_1)")
  rewordTodo(image, "blk0.0", "look ![i](att:at_1)")
  expect(image.blocks[0]!.text).toBe("- [ ] look ![i](att:at_1)")
})

test("deleting a to-do keeps what's nested under it and everything around it", () => {
  const after = (source: string, n: number) => {
    const p = page(source)
    removeTodo(p, `blk0.${n}`)
    return p.blocks.map((b) => b.text)
  }
  expect(after(LIST, 0)).toEqual([
    "- plain\n  - [x] nested **bold**\n- [ ] same\n\n1. [ ] numbered",
  ])
  expect(after(LIST, 1)).toEqual(["- [ ] same\n  - plain\n- [ ] same\n\n1. [ ] numbered"])
  expect(after(LIST, 3)).toEqual(["- [ ] same\n  - plain\n    - [x] nested **bold**\n- [ ] same"])
  expect(after("- [ ] a\n- [ ] b\n- c", 1)).toEqual(["- [ ] a\n- c"])
  expect(after("- [ ] two\n  lines\n- [ ] b", 0)).toEqual(["- [ ] b"])
  expect(after("> - [ ] a\n>   - b\n> - [ ] c", 0)).toEqual(["> - b\n> - [ ] c"])
  expect(after("- [ ] a\n\n  More.\n- [ ] b", 1)).toEqual(["- [ ] a\n\n  More."])
  expect(after("- [ ] only", 0)).toEqual([])

  const p = toRich(page("Intro", "- [ ] a\n   - [ ] b\n      - c\n- [ ] d"))
  removeTodo(p, todosOf(p)[0]!.id)
  expect(richMarkdown(p)).toBe("Intro\n\n- [ ] b\n   - c\n- [ ] d")
})
