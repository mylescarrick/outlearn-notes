# Page format

Each page in a Space is one UTF-8 Markdown file in the Space's Artifacts repo. The format is
readable and diffable in any git client, and gives every top-level block a stable ID that tools
and the app can address. The server's TypeScript parser (`server/src/format.ts`) and the app's
future Rust parser are both tested against the files in `fixtures/`.

## Files and paths

- A page lives at `pages/<path>.md`, where `<path>` is one or more slugs joined by `/`, such as
  `projects/notes-app`. A slug is lowercase ASCII letters, digits and single hyphens:
  `[a-z0-9]+(-[a-z0-9]+)*`, at most 64 characters.
- The page tree comes from the paths: `projects/notes-app` is a child of `projects`. A parent page
  need not exist.
- An archived page moves to `archive/<path>.md`, unchanged otherwise.

## Layout

```markdown
---
id: pg_3k9x2m7q
title: Notes app
tags: [rune, cloudflare]
---

<!-- b:7f3a -->
# Notes app

<!-- b:09c1 -->
The first paragraph.
```

1. **Frontmatter** comes first: a line `---`, then YAML, then a line `---`.
   - `id` (required): the page's permanent ID, `pg_` and 8 characters from `[a-z0-9]`. It never
     changes when the page moves.
   - `title` (required): a string.
   - `tags` (optional): a list of strings.
   - Any other key is kept as is and written back after the known ones, in its original order.
2. **Blocks** follow. Each top-level block starts with a marker line `<!-- b:<id> -->`, where
   `<id>` is 4 to 12 characters from `[a-z0-9]`, unique within the page. The block's Markdown is
   every line after its marker up to the next marker or the end of the file.

## Reading

- Leading and trailing blank lines of a block are not part of it. The block's `text` is the rest,
  with lines joined by `\n`.
- Markdown before the first marker, or a whole body without markers, has no IDs yet. It is split
  into blocks by the rules below, and each gets a new ID. The same applies to text a tool or the
  app inserts.
- A marker line is recognised only outside fenced code blocks, so a fence can show a marker.
- A block with a duplicate ID keeps its text and gets a new ID.
- A block whose text is empty is dropped.
- Line endings `\r\n` are read as `\n`.

### Splitting Markdown into blocks

Read line by line:

- A **fenced code block** (a line starting with three or more `` ` `` or `~`, up to the matching
  closing fence or the end of the input) is one block, blank lines included.
- An **ATX heading** (`#` to `######` then a space) is one block on its own.
- A **list** (lines starting with `-`, `*` or `+`, or digits then `.` or `)`, each followed by a
  space or tab, or `- [ ]` / `- [x]` task items) continues through blank lines while the next
  non-blank line is another item or is indented. Each list is one block.
- A **table**, **block quote** or **paragraph** runs until the next blank line, and is one block.
- A **thematic break** (`---`, `***` or `___` on its own line) is one block.

## Writing

Writers produce one canonical form, so a read followed by a write changes nothing:

```
---\n
<frontmatter YAML>\n
---\n
\n
<!-- b:<id> -->\n
<block text>\n
\n
<!-- b:<id> -->\n
<block text>\n
```

- Frontmatter keys come in the order `id`, `title`, `tags`, then the others. `tags` is written in
  flow style (`[a, b]`) and left out when empty. Strings are written plain when YAML reads them
  back as the same string, and double-quoted otherwise.
- Blocks are separated by one blank line; the file ends with exactly one `\n`.
- A page without blocks is the frontmatter followed by `\n`.

## Attachments

A page refers to an attachment with a Markdown link or image whose target is `att:<attachmentId>`,
such as `![Diagram](att:at_5h2k8d0w)`. The file itself lives outside the repo.

## Fixtures

`fixtures/<name>.md` is an input file. `fixtures/<name>.json` is what reading it must give: the
frontmatter, and the blocks with their IDs, or `null` for an ID that the reader assigns.
`fixtures/<name>.out.md`, where present, is what writing it back must give, with every assigned ID
replaced by `????`; without it, writing must give the input unchanged.
