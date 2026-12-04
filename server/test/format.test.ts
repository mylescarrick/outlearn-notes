import { expect, test } from "bun:test"
import { Glob } from "bun"
import { join } from "node:path"
import { parsePage, readPage, splitBlocks, writePage } from "../src/format"

// Every fixture in spec/fixtures: reading gives the .json, and writing back
// gives the .out.md (or the input itself), with assigned IDs as ????.
const dir = join(import.meta.dir, "../../spec/fixtures")
const names = [...new Glob("*.json").scanSync(dir)].map((f) => f.replace(/\.json$/, "")).sort()

test("there are fixtures", () => expect(names.length).toBeGreaterThanOrEqual(4))

for (const name of names) {
  test(`fixture ${name}`, async () => {
    const input = await Bun.file(join(dir, `${name}.md`)).text()
    const expected = await Bun.file(join(dir, `${name}.json`)).json()
    expect(readPage(input)).toEqual(expected)

    const page = parsePage(input)
    for (const [i, b] of page.blocks.entries()) {
      if (expected.blocks[i].id === null) expect(b.id).toMatch(/^[a-f0-9]{4}$/)
    }
    const assigned = new Set(
      page.blocks.filter((_, i) => expected.blocks[i].id === null).map((b) => b.id),
    )
    const written = writePage(page).replace(/<!-- b:([a-z0-9]+) -->/g, (m, id) =>
      assigned.has(id) ? "<!-- b:???? -->" : m,
    )
    const out = Bun.file(join(dir, `${name}.out.md`))
    expect(written).toBe((await out.exists()) ? await out.text() : input)
    // Canonical output is a fixed point.
    expect(writePage(parsePage(writePage(page)))).toBe(writePage(page))
  })
}

test("CRLF reads like LF", () => {
  const page = readPage("---\r\nid: pg_aaaaaaaa\r\ntitle: T\r\n---\r\n<!-- b:abcd -->\r\nHi\r\n")
  expect(page.blocks).toEqual([{ id: "abcd", text: "Hi" }])
})

test("a paragraph is interrupted by a heading but not by a list-like line", () => {
  expect(splitBlocks("para\n# H\nmore\n- not a list")).toEqual([
    "para",
    "# H",
    "more\n- not a list",
  ])
})

test("an unclosed fence runs to the end", () => {
  expect(splitBlocks("```\na\n\nb")).toEqual(["```\na\n\nb"])
})

test("rejects pages without valid frontmatter", () => {
  expect(() => readPage("# no frontmatter")).toThrow("no frontmatter")
  expect(() => readPage("---\ntitle: x\n---\n")).toThrow("id")
  expect(() => readPage("---\nid: pg_aaaaaaaa\n---\n")).toThrow("title")
})
