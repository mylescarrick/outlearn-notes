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
| `todo` | `level` 0–3, `checked?` (only `true` is written), `text`, `marks?`, `notes?` | `- [ ] ` or `- [x] `, indented as bullets, then its notes |
| `quote` | `text`, `marks?` | `> ` |
| `code` | `lang?`, `text` | a fenced block |
| `rule` | | `---` |
| `image` | `attachment`, `caption?`, `width?` (0–1 of the column) | `![caption](att:id)` |
| `table` | `align?`, `widths?`, `rows` | a GFM table; the first row is the header |
| `markdown` | `text` | the text as is (HTML, anything else from a simple page) |

A to-do is under the nearest item above it in its list with a lower `level`, and moves with what
it's under. It sits at most one level below the item above: after edits, the server moves one that
skips a level up to fit, since its Markdown would read as part of that item's text.

A to-do's `notes` are `{"text", "marks?"}`: text with line breaks and marks, left out when blank. In
the Markdown they're paragraphs of the item, indented to its text. Spaces at the start of a line of
notes are lost there, and a line break reads back as one. Paragraphs under a task item, before
anything else in it, read as its notes.

Web addresses in `text` and `notes` (`https://…`, `http://…`) that have no `link` or `code` mark show
as links. They're stored as typed, with no mark.

A `table`'s `rows` is a list of rows, each a list of cells `{"text", "marks?"}` (marks as on text
blocks). A cell is one line: writers turn a line break in a cell into a space. Every row has as
many cells as the widest row (writers pad with `{"text": ""}`), and there is at least one row of
one cell. `align` has one entry per column, `"left"`, `"center"`, `"right"` or `null`, and is left
out when every entry is `null`. `widths` has one entry per column, its share of the table's width:
positive, to 3 decimals and summing to 1 (writers scale them only when the sum is off by more
than 0.01). It is left out when every column is as wide, and dropped when it doesn't have one
entry per column; Markdown can't say it. In the Markdown, a `|` in a cell is written `\|`, in code too.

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
- `move` takes `block` and `after` (a block ID, or none for the top) and changes no `rev`.
- `insert` takes blocks as JSON in `values`, or Markdown in `text`; they get new IDs and `rev` 1.
  The app may give the first one's `id` (12 characters from `[a-z0-9]`), on simple pages too; when
  the page has that block already, the insert does nothing, so it can be sent again safely.
- An edit that replaces a to-do, or deletes it and inserts one with the same words, and says nothing
  of its `notes` keeps them. `"notes": null` removes them. If the block is no longer a to-do, they
  stay as a paragraph after it.
- `replace` and `delete` may carry `rev`, or `expect` (the block's derived Markdown). A block that
  has moved on is a conflict, and nothing in the batch applies.
- `format: "rich" | "simple"` on an update converts the page first; rich to simple is refused
  when it would lose formatting unless `force: true`.

## Converting

- **Simple → rich** is lossless: each simple block splits into one block per paragraph or list
  item (new IDs after the first), with the slice 4 parser's rules. A GFM task item becomes a
  `todo`, with the paragraphs under it as its `notes`; a numbered task item has no rich form and stays Markdown. A block it can't read (a
  numbered list starting past 1, raw HTML) becomes a `markdown` block holding its text, shown as
  source. A GFM table becomes a `table`, unless a cell holds something marks can't say (an image,
  HTML), when it stays Markdown.
- **Rich → simple** writes the derived Markdown as the page and drops the `.json`. Underline,
  colour (in table cells too), captions, image widths and table widths are lost; the server lists what would be lost before it converts.

## Fixtures

`fixtures/rich/<name>.json` is a document; `fixtures/rich/<name>.md` is the Markdown derived from
it. Both parsers must write the `.json` back unchanged and derive the `.md` exactly.
