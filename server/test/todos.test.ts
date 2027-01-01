import { expect, test } from "bun:test"
import type { Page } from "../src/format"
import { notesFromMarkdown, richMarkdown, toRich, toSimple } from "../src/rich"
import {
  addTodo,
  checkTodo,
  levelTodo,
  moveTodo,
  noteTodo,
  openTodos,
  removeTodo,
  rewordTodo,
  todosOf,
  todosUnder,
} from "../src/todos"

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
      parent: "blk2.0",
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
  addTodo(p, { text: "b" }, "aaaabbbbcccc")
  expect(richMarkdown(p)).toBe("Intro\n\n- [x] a\n   - detail\n- [ ] b\n- after\n\nEnd")
  const none = toRich(page("Intro", "- bullet", "End"))
  addTodo(none, { text: "b" })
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
    const id = addTodo(p, { text }, "aaaabbbbcccc")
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

const TREE = `- [x] a

  Notes on **a**.
   - [x] b
      - point
         - [ ] c
   - [x] d
- [ ] e
- plain
   - [x] f`

test("what a to-do is under, and its notes, read the same on both kinds of page", () => {
  const simple = page(TREE)
  const rich = toRich(simple)
  for (const p of [simple, rich, toSimple(rich)]) {
    const todos = todosOf(p)
    const text = (id?: string) => todos.find((t) => t.id === id)?.text
    expect(todos.map((t) => [t.text, t.level, text(t.parent)])).toEqual([
      ["a", 0, undefined],
      ["b", 1, "a"],
      ["c", 3, "b"],
      ["d", 1, "a"],
      ["e", 0, undefined],
      ["f", 1, undefined],
    ])
    expect(todos[0]!.notes).toMatchObject({
      text: "Notes on a.",
      marks: [{ from: 9, to: 10, type: "bold" }],
    })
    expect(todosUnder(todos, todos[0]!.id).map((t) => t.text)).toEqual(["b", "c", "d"])
    // An open to-do keeps the finished ones over it in the list.
    expect(openTodos(todos).map((t) => t.text)).toEqual(["a", "b", "c", "e"])
  }
})

const shape = (p: Parameters<typeof todosOf>[0]) => todosOf(p).map((t) => `${t.level}${t.text}`)
const rich = (source: string) => {
  const p = toRich(page(source))
  return { p, id: (text: string) => todosOf(p).find((t) => t.text === text)!.id }
}

test("a to-do moves with what's under it, as deep as its place allows", () => {
  const { p, id } = rich("- [ ] a\n- [ ] b\n   - [ ] c\n- [ ] d")
  expect(levelTodo(p, id("b"), 3)).toBe(true)
  expect(shape(p)).toEqual(["0a", "1b", "2c", "0d"])
  expect(levelTodo(p, id("a"), 1)).toBe(false)
  levelTodo(p, id("d"), 3)
  expect(shape(p)).toEqual(["0a", "1b", "2c", "3d"])
  // c is at 2 with d under it at 3, so there's no room left.
  expect(levelTodo(p, id("c"), 3)).toBe(false)
  levelTodo(p, id("b"), 0)
  expect(shape(p)).toEqual(["0a", "0b", "1c", "2d"])
})

test("a to-do goes last under another, or out after the ones it was under", () => {
  const { p, id } = rich("- [ ] a\n   - [ ] b\n      - [ ] c\n   - [ ] d\n- [ ] e\n- [ ] f")
  moveTodo(p, id("f"), id("b"))
  expect(shape(p)).toEqual(["0a", "1b", "2c", "2f", "1d", "0e"])
  moveTodo(p, id("b"), null)
  expect(shape(p)).toEqual(["0a", "1d", "0b", "1c", "1f", "0e"])
  moveTodo(p, id("a"), id("c"))
  expect(shape(p)).toEqual(["0b", "1c", "2a", "3d", "1f", "0e"])
  expect(() => moveTodo(p, id("b"), id("c"))).toThrow("under itself")
  expect(() => moveTodo(p, id("e"), id("d"))).toThrow("four deep")
  expect(() => addTodo(p, { text: "x", parent: id("d") })).toThrow("four deep")
  addTodo(p, { text: "x", parent: id("b"), notes: { text: "n" } })
  expect(shape(p)).toEqual(["0b", "1c", "2a", "3d", "1f", "1x", "0e"])
})

test("notes changed in two places are both kept, once", () => {
  const { p, id } = rich("- [ ] a\n\n  one")
  const a = id("a")
  const notes = () => todosOf(p)[0]!.notes?.text
  expect(noteTodo(p, a, { text: "two" }, "one")).toBe(true)
  expect(noteTodo(p, a, { text: "three" }, "one")).toBe(true)
  expect(notes()).toBe("two\n\nthree")
  // Sent again after its answer was lost; and a removal that hadn't seen them.
  expect(noteTodo(p, a, { text: "three" }, "one")).toBe(false)
  expect(noteTodo(p, a, null, "one")).toBe(false)
  expect(notes()).toBe("two\n\nthree")
  expect(noteTodo(p, a, null, "two\n\nthree")).toBe(true)
  expect(notes()).toBeUndefined()
})

test("notes survive being written as Markdown, whatever they say", () => {
  for (const text of [
    "- a list\n- [ ] not a to-do\n1. one\n\n# no heading",
    "https://a.example/x_y_z?q=*1*\n\n> said\n| a | b |",
    "one\n\ntwo\n---\n```\nthree",
    "<b>x</b> & [a](b) 🙂",
  ]) {
    const { p, id } = rich("- [ ] a\n- [ ] b")
    noteTodo(p, id("a"), { text }, "")
    addTodo(p, { text: "sub", parent: id("a") })
    for (const q of [p, toSimple(p), toRich(toSimple(p))]) {
      expect(todosOf(q).map((t) => [t.text, t.level, t.notes?.text])).toEqual([
        ["a", 0, text],
        ["sub", 1, undefined],
        ["b", 0, undefined],
      ])
    }
  }
  expect(notesFromMarkdown("- see [x](https://a.b)\n\n**now**")).toMatchObject({
    text: "- see x\n\nnow",
    marks: [
      { from: 6, to: 7, type: "link", url: "https://a.b" },
      { from: 9, to: 12, type: "bold" },
    ],
  })
})
