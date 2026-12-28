import { expect, test } from "bun:test"
import type { Page } from "../src/format"
import { richMarkdown, toRich } from "../src/rich"
import { addTodo, checkTodo, todosOf } from "../src/todos"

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
