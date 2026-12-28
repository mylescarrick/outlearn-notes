import { expect, test } from "bun:test"
import { Glob } from "bun"
import { join } from "node:path"
import { parsePage, splitBlocks } from "../src/format"
import {
  inlineMarkdown,
  losses,
  markdownToBlocks,
  readRich,
  richMarkdown,
  toRich,
  writeRich,
} from "../src/rich"

// Every fixture in spec/fixtures/rich: the .json writes back unchanged, and
// its derived Markdown is the .md.
const dir = join(import.meta.dir, "../../spec/fixtures/rich")
const names = [...new Glob("*.json").scanSync(dir)].map((f) => f.replace(/\.json$/, "")).sort()

test("there are rich fixtures", () => expect(names.length).toBeGreaterThanOrEqual(1))

for (const name of names) {
  test(`rich fixture ${name}`, async () => {
    const source = await Bun.file(join(dir, `${name}.json`)).text()
    const page = readRich(source)
    expect(writeRich(page)).toBe(source)
    expect(`${richMarkdown(page)}\n`).toBe(await Bun.file(join(dir, `${name}.md`)).text())
  })
}

test("the shared simple fixtures convert to rich without losing a word", async () => {
  const simple = join(import.meta.dir, "../../spec/fixtures")
  for (const file of [...new Glob("*.md").scanSync(simple)].filter((f) => !f.endsWith(".out.md"))) {
    const page = parsePage(await Bun.file(join(simple, file)).text())
    const rich = toRich(page)
    // The first rich block from each simple block keeps its ID.
    for (const b of page.blocks) expect(rich.blocks.some((r) => r.id === b.id)).toBe(true)
    // Its Markdown reads as the same blocks, give or take how they're written.
    const again = toRich({
      ...page,
      blocks: splitBlocks(richMarkdown(rich)).map((text, i) => ({ id: `x${i}aa`, text })),
    })
    expect(again.blocks.map(({ id: _i, ...b }) => b)).toEqual(
      rich.blocks.map(({ id: _i, ...b }) => b),
    )
  }
})

test("Markdown blocks split into one rich block per paragraph or item", () => {
  expect(markdownToBlocks("- a\n  - **b**\n- c\n\n> q1\n>\n> q2")).toEqual([
    { type: "bullet", level: 0, text: "a", marks: [] },
    { type: "bullet", level: 1, text: "b", marks: [{ type: "bold", from: 0, to: 1 }] },
    { type: "bullet", level: 0, text: "c", marks: [] },
    { type: "quote", text: "q1", marks: [] },
    { type: "quote", text: "q2", marks: [] },
  ])
  // To-dos keep their level and tick, under other list items too.
  expect(markdownToBlocks("- [ ] buy *milk*\n   - [x] done\n- plain")).toEqual([
    {
      type: "todo",
      level: 0,
      checked: false,
      text: "buy milk",
      marks: [{ type: "italic", from: 4, to: 8 }],
    },
    { type: "todo", level: 1, checked: true, text: "done", marks: [] },
    { type: "bullet", level: 0, text: "plain", marks: [] },
  ])
  // A loose item with two paragraphs, a numbered task and HTML stay as Markdown.
  for (const md of ["- a\n\n  more\n- b", "1. [ ] todo", "<b>hi</b>"]) {
    expect(markdownToBlocks(md)).toEqual([{ type: "markdown", text: md }])
  }
})

test("GFM tables become table blocks; ragged rows are padded on write", () => {
  expect(markdownToBlocks("| a | *b* |\n| :-- | --- |\n| 1 |")).toEqual([
    {
      type: "table",
      align: ["left", null],
      rows: [
        [
          { text: "a", marks: [] },
          { text: "b", marks: [{ type: "italic", from: 0, to: 1 }] },
        ],
        [{ text: "1", marks: [] }],
      ],
    },
  ])
  const page = readRich(
    JSON.stringify({
      format: "rich",
      version: 1,
      id: "pg_aaaaaaaa",
      title: "T",
      blocks: [
        {
          id: "aaaa",
          type: "table",
          align: [null, null],
          rows: [
            [{ text: "h" }, { text: "two\nlines" }],
            [{ text: "u", marks: [{ from: 0, to: 1, type: "underline" }] }],
          ],
        },
      ],
    }),
  )
  // Cells are one line, every row is as wide as the widest, and an all-null
  // alignment is left out.
  expect(page.blocks[0]).toEqual({
    id: "aaaa",
    rev: 1,
    type: "table",
    rows: [
      [{ text: "h" }, { text: "two lines" }],
      [{ text: "u", marks: [{ from: 0, to: 1, type: "underline" }] }, { text: "" }],
    ],
  })
  expect(richMarkdown(page)).toBe("| h | two lines |\n| --- | --- |\n| u |  |")
  // Marks inside cells count when converting to simple.
  expect(losses(page)).toEqual(["underline"])
})

test("marks count code points, so Rust and TypeScript agree", () => {
  // "🙂" is one code point, two UTF-16 units and four UTF-8 bytes.
  const [block] = markdownToBlocks("🙂 **bold**")
  expect(block).toMatchObject({ text: "🙂 bold", marks: [{ type: "bold", from: 2, to: 6 }] })
  expect(inlineMarkdown("🙂 bold", [{ type: "bold", from: 2, to: 6 }])).toBe("🙂 **bold**")
})

test("marks are merged, clipped and sorted on write", () => {
  const page = readRich(
    JSON.stringify({
      format: "rich",
      version: 1,
      id: "pg_aaaaaaaa",
      title: "T",
      blocks: [
        {
          id: "aaaa",
          type: "paragraph",
          text: "abcdef",
          marks: [
            { from: 3, to: 99, type: "italic" },
            { from: 0, to: 2, type: "bold" },
            { from: 2, to: 4, type: "bold" },
            { from: 1, to: 1, type: "strike" },
            { from: 0, to: 1, type: "color", color: "red" },
          ],
        },
      ],
    }),
  )
  expect(page.blocks[0]).toEqual({
    id: "aaaa",
    rev: 1,
    type: "paragraph",
    text: "abcdef",
    marks: [
      { from: 0, to: 4, type: "bold" },
      { from: 3, to: 6, type: "italic" },
    ],
  })
})

test("table widths are shares of the table, rounded, and left out when equal or ill-fitting", () => {
  const widths = (w: unknown) =>
    readRich(
      JSON.stringify({
        format: "rich",
        version: 1,
        id: "pg_aaaaaaaa",
        title: "T",
        blocks: [{ id: "aaaa", type: "table", widths: w, rows: [[{ text: "a" }, { text: "b" }]] }],
      }),
    ).blocks[0] as { widths?: Array<number> }
  // Off by more than rounding: scaled to sum to 1.
  expect(widths([2, 1]).widths).toEqual([0.667, 0.333])
  // Off only by rounding: rounded, not scaled, so a writer's values stay put.
  expect(widths([0.6004, 0.3999]).widths).toEqual([0.6, 0.4])
  for (const dropped of [[0.5, 0.5], [1], [0.7, 0.3, 0.1], [1.3, -0.3], "wide"]) {
    expect(widths(dropped)).not.toHaveProperty("widths")
  }
})

test("converting back to simple lists what would be lost", async () => {
  const page = readRich(await Bun.file(join(dir, "basic.json")).text())
  expect(losses(page).sort()).toEqual(["image widths", "table widths", "text colour", "underline"])
})

test("a block of an unknown type survives and shows as a comment", () => {
  const source = writeRich(
    readRich(
      JSON.stringify({
        format: "rich",
        version: 1,
        id: "pg_aaaaaaaa",
        title: "T",
        blocks: [{ id: "aaaa", type: "toggle", rev: 2, open: true }],
      }),
    ),
  )
  expect(source).toContain(`{"id":"aaaa","rev":2,"type":"toggle","open":true}`)
  expect(richMarkdown(readRich(source))).toBe("<!-- unsupported block: toggle -->")
})
