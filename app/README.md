# Notes for macOS

A native app in [Rune](https://github.com/anomalyco/rune): sign in, list your Personal and Team
Spaces, browse each Space's page tree, and read and edit pages.

Editing works on blocks: click a block to edit its Markdown source in place. Clicking away saves
it (a blank line splits it into more blocks; emptying it deletes it), Escape discards, and ⌘S also
saves a version (a commit) now. **Add a block** adds one at the end, and **New page** creates a
page. If someone else (a person, or an agent over MCP) changed the block since you opened it, the
save is refused, the page reloads with their version, and your text is shown so you can copy it.
Viewers can't edit.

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
`com.mylescarrick.notes.session`, so the next launch opens signed in. **Sign out** deletes it.

Against `bun run dev` instead, use `NOTES_SERVER=http://localhost:5173`; the dev login signs you
in without Access.

## How sign-in works

The app signs in the way an MCP client does: dynamic client registration, then the authorization
code flow with PKCE, with the code arriving on a loopback redirect
(`http://127.0.0.1:<random port>/callback`, RFC 8252). Its tokens are bound to the `<server>/mcp`
resource, which covers `/mcp/api/`. Access tokens live an hour and refresh on their own.

## Checking it without a window

Debug builds have Rune's headless tooling. The scenes use sample data and stay off the network
and the Keychain:

```sh
cargo run -p notes-app -- --scene page --snap page.png --scale 2      # also editing, conflict, signed-out, signing-in, loading
cargo test -p notes-app
```

## Not yet

- Rich (WYSIWYG) editing. Source editing is a stepping stone; the plan is a real rich editor, with
  Markdown as an output format or an optional "simple" page format (see the plan document).
- A Rust page-format parser: the server returns pages as blocks with IDs and splits new text
  itself. It's needed once the app edits offline or richly.
- Moving blocks, renaming pages, and attachments (`att:` images show as a missing image).
