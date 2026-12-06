# Rich page format

A Space holds two kinds of page. **Simple** pages are the Markdown files in `page-format.md`.
**Rich** pages store a block document as JSON, so they can hold what Markdown can't say
(underline, colour, captions and sizes on images, page links). Markdown stays an output format
for rich pages: the server writes a derived Markdown file next to each one, in the same commit.

## Files

- `pages/<path>.json` is the page. It is the source of truth.
- `pages/<path>.md` is derived from it on every write, in the simple format, with
  `format: rich` in its frontmatter. Readers that see a `.json` for a path ignore the `.md`;
  editing the `.md` by hand changes nothing (the next write replaces it).
- A path has one page: a `.json` and a hand-made `.md` at the same path is an error the server
  reports, and it reads the `.json`.
- Archiving moves both files to `archive/`.

## Document

```json
{"format":"rich","version":1,"id":"pg_3k9x2m7q","title":"Notes app","tags":["rune"],"extra":{},"blocks":[
{"id":"7f3a","rev":1,"type":"heading","level":1,"text":"Notes app"},
{"id":"09c1","rev":4,"type":"paragraph","text":"Plain, bold and red.","marks":[{"from":7,"to":11,"type":"bold"},{"from":16,"to":19,"type":"color","color":"#e05252"}]},
{"id":"b2e4","rev":1,"type":"bullet","level":0,"text":"one"},
{"id":"b2e5","rev":1,"type":"bullet","level":1,"text":"nested"},
{"id":"c3d5","rev":2,"type":"code","lang":"ts","text":"const a = 1\n\nconst b = 2"},
{"id":"d4e6","rev":1,"type":"image","attachment":"at_5h2k8d0w","caption":"Diagram","width":0.6}
]}
```

- Blocks are a **flat list**. Nesting is a list item's or to-do's `level` (0 to 3), as in the
  editor; there are no child blocks. Consecutive bullets, numbered items and to-dos make one
  Markdown list.
- Every block has `id` (as in the simple format), `rev` (starts at 1, goes up by one each time
  the block changes; edits name the `rev` they were based on, see Edits) and `type`.
- One block per paragraph or list item. A `\n` in `text` is a line break inside it.

### Block types

| type | fields | Markdown |
| --- | --- | --- |
| `paragraph` | `text`, `marks?` | the text |
| `heading` | `level` 1–6, `text`, `marks?` | `#` × level |
| `bullet` | `level` 0–3, `text`, `marks?` | `- `, indented 3 spaces per level |
| `numbered` | `level` 0–3, `text`, `marks?` | `1. ` (numbered in order) |
| `todo` | `level` 0–3, `checked?` (only `true` is written), `text`, `marks?` | `- [ ] ` or `- [x] `, indented as bullets |
| `quote` | `text`, `marks?` | `> ` |
| `code` | `lang?`, `text` | a fenced block |
| `rule` | | `---` |
| `image` | `attachment`, `caption?`, `width?` (0–1 of the column) | `![caption](att:id)` |
| `markdown` | `text` | the text as is (a table, HTML, anything else from a simple page) |

A reader keeps a block of an unknown `type` as it is and shows it as unsupported; the Markdown
for it is a comment, `<!-- unsupported block: <type> -->`.

### Marks

`{"from", "to", "type", …}`, with `from` and `to` counted in **Unicode code points** of `text`
(not UTF-8 bytes or UTF-16 units, so Rust and TypeScript count the same). Ranges of one type
don't overlap or touch; writers merge them. Sorted by `from`, then `type`.

| type | fields | Markdown |
| --- | --- | --- |
| `bold`, `italic`, `strike`, `code` | | as in slice 4's writer |
| `underline` | | the text, unmarked |
| `link` | `url` | `[text](url)` |
| `color` | `color` (`#rrggbb`, lowercase) | the text, unmarked |
| `page` | `page` (`pg_…`) | `[text](notes:pg_…)` |

## Writing

One canonical form, so a read followed by a write changes nothing, and git diffs show one line
per changed block: the document's fields on the first line, then each block on its own line,
then `]}` and a final `\n`. Keys in the order shown above; fields left out when empty or default
(`marks: []`, `level: 0` on lists, `extra: {}` stays).

## Edits

Block edits as on simple pages (`replace`, `insert`, `delete`, `move`):

- `replace` takes the block as JSON in `value` (its `id` is kept and its `rev` goes up), or
  Markdown in `text`, which converts to one or more blocks (the first keeps the ID). Marks Markdown
  can't say are lost then, and the answer's `notes` say so.
- `insert` takes blocks as JSON in `values`, or Markdown in `text`; they get new IDs and `rev` 1.
- `replace` and `delete` may carry `rev`, or `expect` (the block's derived Markdown). A block that
  has moved on is a conflict, and nothing in the batch applies.
- `format: "rich" | "simple"` on an update converts the page first; rich to simple is refused
  when it would lose formatting unless `force: true`.

## Converting

- **Simple → rich** is lossless: each simple block splits into one block per paragraph or list
  item (new IDs after the first), with the slice 4 parser's rules. A GFM task item becomes a
  `todo`; a numbered task item has no rich form and stays Markdown. A block it can't read (a
  table, raw HTML) becomes a `markdown` block holding its text, shown as source.
- **Rich → simple** writes the derived Markdown as the page and drops the `.json`. Underline,
  colour, captions and widths are lost; the server lists what would be lost before it converts.

## Fixtures

`fixtures/rich/<name>.json` is a document; `fixtures/rich/<name>.md` is the Markdown derived from
it. Both parsers must write the `.json` back unchanged and derive the `.md` exactly.
