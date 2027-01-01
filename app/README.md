# Guillam for Mac, iPhone and iPad

A native app in [Rune](https://github.com/anomalyco/rune): sign in, list your Personal and Team
Spaces, browse each Space's page tree, and read and edit pages.

On Mac choose **Chat** (⌘1), **Both** (⌘2) or **Page** (⌘3). Drag the divider to resize chat
beside the editor, or double-click it to reset the split. Guillam remembers the layout on this Mac.
Narrow windows show one side at a time. Opening a source brings its page forward.

Both apps show the same recent requests, sources, changes and Undo. **Needs you** collects
proposals, changed sources and due follow-ups. Save a date
in Sydney time, edit the draft, cancel just the follow-up, or finish the original to-do. On iPhone,
open **Details** on a synced personal rich to-do and choose **Bring back** to propose a follow-up
without AI. Done on a follow-up finishes only that to-do. Ticking it on its page ticks its children too.

Ask Guillam to remember a line from your request or a personal page. Check the exact words and
source, then choose **Save to memory**. Editing **Memory** yourself stops Guillam looking up older
answers and clears pending suggestions. Your own history and pages remain.

For example, ask “Review my packing list tomorrow at 8am and tell me what’s missing for a hot day.”
Check the question, pages, date and number of reviews before approving. A review can compare up
to four personal pages but can’t change them. A one-off uses the original content. A series of
two to four weekly reviews reads the latest version each time. Each answer appears in **Needs you**.
If a page changes during a review, ask again. **Stop series** discards any answer in progress and
cancels future reviews. It leaves earlier answers in place. Chat and reviews send personal
content to Workers AI and may incur charges. Signing out does not stop an approved series.

Turn on the weekly brief for a snapshot now
and at 9am Sydney time each Monday. The server does this work even when the apps are closed.

Pages edit in place in a rich editor (`src/rich.rs`) that offers only what Markdown can say:
headings, paragraphs, bullet and numbered lists, quotes, code blocks, rules, bold, italic,
strikethrough, inline code and links. The formatting bar, ⌘B and ⌘I, and Markdown typed at a
line's start (`# `, `- `, `1. `, `> `, ` ``` `, `---`) apply them. Return starts a new paragraph
and Shift-Return a line break. Pages stay plain Markdown on the server: each paragraph or list is
one block, written in one canonical form, and an edit only touches the blocks whose Markdown
changed. Emphasis Markdown can't express inside a word (`**~~a~~**bcd`) widens to the whole word
rather than be lost.

**Rich pages** are the default for pages made in the app (**New page**); pages an agent makes over
MCP stay simple unless it asks. The server stores a rich page as block JSON
(`spec/rich-format.md`) and writes Markdown beside it as an output. On a rich page the editor also
offers underline and red, green and blue text, and an image block has a caption and Small, Medium
and Full widths. Edits go back as the blocks that changed, each checked against its `rev`.
**Make simple** in the toolbar converts a page to Markdown, but first says what it would lose
(colour, underline, image widths) and asks; **Make rich** converts back.

**`/`** at a line's start (or after a space) opens a menu of blocks to make: headings, lists,
to-do, quote, code, divider, image and a page link; type to filter, arrows and Return to pick,
Escape to close. **`[[`** opens a picker of the Space's pages and puts the page in as a chip; a
click on the chip opens it, once unsaved edits have landed. On a simple page the link goes in as
Markdown, `[title](notes:<page id>)`. **To-dos** (rich pages): `/to-do`, or `[] ` at a line's
start; click the box to tick it, which ticks the to-dos under it too, with Undo. Tab and Shift-Tab
move one in and out with what's under it, up to three deep. Return starts the next one; on an empty
one it moves out, then ends the list. Shift-Return starts a to-do's **notes**, where Return adds a
line and Return on an empty last line starts the next to-do. Web addresses in to-dos and their notes
show as links and open on a click; paste one over words to link them, or use **Link**, which also
finds pages by name. In the editor a to-do is a paragraph that starts with a checkbox
chip, and a page link is a chip too: Rune's atomic `Mark::Pill`, which the caret steps over.

Blocks the editor can't show that way (images, tables, code with a language, a list item with two
paragraphs) render as they are, and a click edits their Markdown source; Escape discards.

Edits save a moment after typing stops and when the editor loses focus; ⌘S also saves a version
(a commit) now. **New page** creates a page with its heading selected, and a heading at the top of
a page renames it. If someone else (a person, or an agent over MCP) changed those blocks since
you loaded them, the save is refused, the page reloads with their version, and your text is
shown so you can copy it. Viewers can't edit.

**Images**: drop image files on the page, paste a picture or image files, or use **Insert
image**. Each uploads to the Space (`POST /mcp/api/spaces/<space>/attachments`, then the signed
upload URL) and goes in as `![name](att:<id>)` after the block at the caret (an image block on a rich page). Images on a page
download through short-lived signed URLs and are cached in
`~/Library/Caches/education.outlearn.notes/attachments`, since an attachment never changes.

It reads through the server's JSON API (`server/src/api.ts`, under `/mcp/api/`), never from
Artifacts directly, so every read goes through the same operations and role checks as the MCP
tools.

## Running it

On a Mac with Rust (the toolchain is pinned in `rust-toolchain.toml`), from the repository root:

```sh
NOTES_SERVER=https://<your notes host> cargo run -p notes-app
```

`NOTES_SERVER` only fills in the server field; you can type it instead. Click **Sign in**: the
browser opens the server's `/authorize` page behind Cloudflare Access, and after **Allow** the app
has your Spaces. The session (a refresh token and the app's client ID) stays in the Keychain under
`education.outlearn.notes.session`, so the next launch opens signed in. **Sign out** deletes it.

Against `bun run dev` instead, use `NOTES_SERVER=http://localhost:5173`; the dev login signs you
in without Access.

## On iPhone and iPad

The same crate builds a universal iOS app (`src/phone.rs`). iPhone uses portrait. iPad supports
all four orientations and keeps the workspace centred in wide windows. It opens on **To-dos** with the add field
ready; **Add to** files a to-do under a page, and a page's heading in the list opens that page.
**Chat** sends what you type or dictate to your assistant (`server/src/assistant.ts`) and lists what it
answered, changed and read, with Undo; a request made offline is kept and sent later.
**Pages** opens previously read pages offline. Tap a paragraph to change it or **Add text** to
start another. If someone changed the same paragraph, the phone keeps both versions. For a to-do,
use the indent controls to nest it up to three steps below a top-level task. **Details** lets you
add notes, links and sub-to-dos. Tap a link to open it, hold to edit the words around it, or use
**Edit** beside Notes even when the entire note is a link. To-dos are
kept in a file on the phone (`Library/Application Support/education.outlearn.notes/phone.json`), so
they work offline and signed out. Once you sign in, the phone sends what you added and ticked, and
lists the to-dos on every page. A banner above the list says when they aren't reaching the server,
because you're signed out, partway through signing in or offline, and offers the next step.

Unsent work stays with its server and account. After signing in, confirm before attaching work
captured while signed out or on an older version that did not record the account. If a Team Space
refuses your edits or new to-dos, **Review** lets you move them to “Unsent from …” in Personal, where
Guillam can read them. To-dos take their notes and the new to-dos under them. **Back** leaves them
all on the phone.

```sh
rustup target add aarch64-apple-ios-sim
NOTES_PUBLIC_URL=https://<your notes host> app/scripts/bundle-ios.sh sim out
xcrun simctl install booted out/Guillam.app && xcrun simctl launch booted education.outlearn.notes
```

A build with `NOTES_PUBLIC_URL` set signs in to that server; without it, the sign-in screen asks for
the address.

`app/scripts/testflight-ios.sh <build-number> out` signs the app and uploads it for TestFlight with an
App Store Connect API key; its header lists the variables it needs.

## How sign-in works

The app signs in the way an MCP client does: dynamic client registration, then the authorization
code flow with PKCE, with the code arriving on a loopback redirect
(`http://127.0.0.1:<random port>/callback`, RFC 8252), or on an iPhone, where the browser is Safari,
on the app's own scheme (`education.outlearn.notes:/callback`). The iPhone app keeps a sign-in under
way in the Keychain, so Safari's answer still counts if iOS closed the app meanwhile. Its tokens are bound to the `<server>/mcp`
resource, which covers `/mcp/api/`. Access tokens live an hour and refresh on their own.

## Checking it without a window

Debug builds have Rune's headless tooling. The scenes use sample data and stay off the network
and the Keychain:

```sh
cargo run -p notes-app -- --scene page --snap page.png --scale 2      # also rich, rich-page, slash-menu, page-picker, convert-refused, editing, uploading, conflict, signed-out, signing-in, loading
cargo run -p notes-app -- --scene guillam --snap assistant.png --scale 2 # also guillam-chat, guillam-page, guillam-empty, guillam-followups, guillam-memory, guillam-unsent
NOTES_PHONE=1 cargo run -p notes-app -- --scene needs-you --snap phone.png --scale 2  # also ask, ask-proposal, ask-card, ask-result, ask-empty, ask-refused, followups, memory, nested, details, page, recover, recover-todos
cargo test -p notes-app
```

## Not yet

- Tables and dragging blocks to reorder (see the plan document). Tables and code with a language
  still edit as Markdown source. Page links stay within a Space.
- A Rust page-format parser: the server returns pages as blocks with IDs and splits new text
  itself. It's needed once the app edits offline or richly.
- Moving blocks, renaming pages, and attachments (`att:` images show as a missing image).
