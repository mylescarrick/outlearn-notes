# Guillam Personal

Guillam Personal (formerly Notes) keeps the Notes deployment and bundle identifiers. `server/`
is the Worker and MCP server. `app/` is the Rune client for Mac and iPhone.
The plan and decisions: https://ampcode.com/artifacts/notes-app-on-rune-cloudflare-artifacts-research-and-first-sl-4a9dad3e-3fb8-4da7-bdc4-265750f21b16

## Rules

- Use the `cf` CLI and `server/cloudflare.config.ts`. Never add Wrangler or a `wrangler.jsonc`.
- Never commit deployment values (account IDs, hostnames, Access team domain or AUD tag) or
  secrets. Deploys read them from the environment (`server/README.md`, "Deploying").
- Operations live in `server/src/ops.ts`, with their access checks. MCP tools (`src/mcp.ts`) and
  any future HTTP API stay thin wrappers over it.
- A Space's Durable Object is its only writer; nothing else pushes to its Artifacts repo.
- The page format is a contract shared with the future Rust app: change
  `spec/page-format.md`, `spec/fixtures/` and `server/src/format.ts` together.
- Migrations only add tables and nullable columns.

## Deciding without asking

Myles wants work to keep moving on informed choices that he reviews later.

- When a convention settles a question, or a compatible one can be adapted, follow it and carry
  on. Look in this repo first, then his other projects (Guillam, Portona, outlearn26) and
  his plan documents, then the vendor's documented practice (Cloudflare, Apple, Anthropic, Rune).
- List each choice he might have made differently, with its reason, under "Decisions to review" in
  the work's plan or design document, or in your final reply when it has none.
- When one part is blocked, finish the parts that aren't.
- Ask him only for what he alone can give: credentials and sign-ins, spending he hasn't approved,
  and the pushes, tags, deploys and uploads that the sections below say need his approval. Put
  those requests together in one message, each with what it will do and its maximum cost.

## Commands (from `server/`)

- `bun check` typechecks, `bun fmt` formats, `bun test` runs every test (it builds the Worker
  first when sources changed). Don't add scripts named `check`, `fmt` or `test`.
- `bun run dev` starts `cf dev` and applies migrations to its local D1. In an orb it runs as the
  `notes-dev` service (`amp orb services ensure`); `.agents/setup` prepares a fresh orb.
- `bun run deploy` deploys with the Amp project's `NOTES_*` environment variables and refuses
  without them. Deploying needs `bun run cf-login` first; Myles approving that sign-in covers the
  batch's deploys ("Cloudflare access" below).
- `bun run types` regenerates `.cloudflare/types` after changing `cloudflare.config.ts`.

## GitHub mirror, CI and releases

- `origin` (Amp) is the source of truth. The public mirror is
  https://github.com/mylescarrick/outlearn-notes, the `github` remote (`.agents/setup` adds
  it). After pushing `main` to `origin`, push it to `github` too: `git push github main`.
  Pushing needs Myles's approval, as for `origin`.
- `.github/workflows/ci.yml` runs on every push to `main` and every pull request: the server's
  `bun check` and `bun test`, and the app's clippy and tests on macOS.
- `.github/workflows/release.yml` runs on a `v*` tag pushed to `github`, which must match
  `app/Cargo.toml`'s version. It reruns CI, builds an ad-hoc-signed `Guillam.app` on macOS
  (`app/scripts/bundle-mac.sh`) and attaches the zip to a GitHub release. If the tag is the
  newest, it also applies D1 migrations and deploys the server with the scoped token in the
  GitHub `production` environment (`server/README.md`, "Deploying from a tag"). Tagging is
  deploying, so it needs Myles's approval.
- `.github/workflows/mac-cache.yml` keeps the macOS release-build cache on `main` that the
  release job restores (a tag's own cache serves only that tag). It runs when `Cargo.lock`,
  the `Cargo.toml`s or the toolchain change, and weekly. Let it finish before tagging after a
  version bump, or the release falls back to an older cache.
- Code is dual-licensed `MIT OR Apache-2.0` (`LICENSE-MIT`, `LICENSE-APACHE`).

## The app (`app/`, macOS and iPhone)

- Build and run it on a Mac satellite: `cargo build -p notes-app`, `cargo test -p notes-app`, and
  headless checks with `./target/debug/notes --scene guillam --snap out.png --scale 2`.
  See `app/README.md` for the chat, page and review scenes on both platforms.
- On iOS the same binary is the iPhone app (`app/src/phone.rs`): To-dos first, kept in a file on
  the phone and synced with `/mcp/api/todos`. Previously opened pages are editable offline;
  `app/src/pending.rs` reconciles text changes. `NOTES_PHONE=1 ./target/debug/notes` previews it on a Mac, with
  scenes `todos`, `nested`, `details`, `empty`, `topics`, `ask`, `ask-proposal`, `ask-empty`, `ask-refused`,
  `needs-you`, `followups`, `memory`, `signed-out` and `page`. `app/scripts/bundle-ios.sh sim <dir>`
  builds it for the simulator, `device` for a phone (unsigned). `app/scripts/testflight-ios.sh`
  signs and uploads it, which needs Myles's approval each time.
- Rune is pinned to one `dev` rev in `app/Cargo.toml`. Don't move it to `c05c58d` or later until
  Rune's editor keeps `notes:` links: from there, editing a page deletes them.
- The app reads only through the server's JSON API (`server/src/api.ts`), never Artifacts.
- In an orb, `cf dev` listens on `[::1]` only, while a Mac port forward connects to 127.0.0.1;
  relay 127.0.0.1:5173 to `[::1]:5173` in the orb to point the app at the local server.

## Cloudflare access

Adapted from portona-deploy and outlearn26.

- No long-lived Cloudflare API tokens, with one exception: the release workflow's token, which
  lives only as a secret in the GitHub `production` environment (v* tags only). Never copy it
  anywhere else. Everything else signs in with Myles's own scoped OAuth login:
  `bun run cf-login`. Its scope sets are in `server/scripts/lib/cf.ts`: `deploy`, the default,
  covers Workers scripts, D1, R2, KV and Artifacts; `access` (`--scopes access`) adds Cloudflare
  Access, for setting up `/authorize`; `debug` (`--scopes debug`) adds Workers logs and
  tail; `ai` (`--scopes ai`) adds calling Workers AI, for the assistant in `cf dev`.
- In an orb, `cf-login` prints an `ACTION REQUIRED cloudflare-login` line with a link and code, and
  exits 75. Do everything else that can go first, because the code lasts 5 minutes. Then end your
  turn with the whole link, whose `?user_code=` fills in the code, as a Markdown link, when it
  expires in Sydney time, and the code alone in a `copy` code block in case the page asks for it.
  Never put the code in bold or inline: Myles copies it on his phone. Once he approves, rerun it;
  if it expired, rerunning gives a new link.
- Keep one login for a whole sequence of work, so Myles approves one code rather than one per
  deploy. Before asking, work out what the sequence needs and sign in once with the smallest scope
  set that covers all of it: changing sets needs a new approval.
- Don't revoke the login because a task, deploy or check is finished: Myles often follows with
  more. Leave it signed in between tasks and while waiting for him. Revoke it
  (`bun run cf-login -- --logout`) only when he says the work is done or asks you to, or just
  before the thread is archived. Say in your reply when it's still open, without asking to close it.
- Myles approving a batch's sign-in also approves its server deploys by hand (`bun run deploy`, and
  the add-only migrations it needs), so don't ask before each one. When you show the code, say what
  the batch will deploy. Deploy only that batch's work, once `bun check` and `bun test` pass, and
  tell him what went live. Anything outside the batch, a release tag, and a push still need his yes.
- Run cf with `CLOUDFLARE_API_TOKEN` unset (`env -u CLOUDFLARE_API_TOKEN`, as `bun run deploy`
  does), because cf prefers a token over the login. Never run `cf auth login --force` or
  `cf auth logout` by hand while another task may hold the default login.
- Never store the login in `.agents/setup` or a snapshot, and never put a token in Git,
  `.dev.vars` or chat.
