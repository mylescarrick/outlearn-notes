# Guillam server

A remote MCP server on Cloudflare Workers for notes in Personal and Team Spaces.

## How it fits together

| Piece | Role |
| --- | --- |
| `src/server.ts` | The Worker entry. `@cloudflare/workers-oauth-provider` serves `/token`, `/register` and the `.well-known` metadata, checks the access token on `/mcp`, and passes the signed-in user to it. |
| `src/auth.ts` | `/authorize`: Cloudflare Access signs the user in (Google or one-time PIN); this page checks Access's JWT, asks the user to approve the client, and completes the grant. |
| `src/mcp.ts` | The MCP tools and the `notes://<space>/<page>` resources, on the Agents SDK's `createMcpHandler` (MCP SDK v2). Thin: each tool calls one operation. |
| `src/api.ts` | The macOS and iPhone apps' JSON API under `/mcp/api/`: read `me`, `spaces`, a Space's `pages` and one page; create a page, apply block edits, move it with its subpages or archive and restore it (`PATCH`, `path`, `archived`), and save a version; list, add, change and delete `todos`, with their notes and what's under them; `search` page text. Under `/mcp` so the same OAuth tokens work; as thin as the tools. A block edit with `expect` (the text it was based on) is refused with 409 if the block changed since, and an insert with an `id` the page already has does nothing, so either can be sent again. |
| `src/assistant.ts` | One `Assistant` Durable Object per user. The Agents SDK's `PiHarness` and Lifecycle jobs share its alarm. Pi uses `ops.ts` in the Personal Space only and records changes for Undo. |
| `src/followups.ts` | Revision-checked review cards in the Assistant's SQLite. The page owns the task. Only an explicit Done decision ticks it through `ops.ts`. |
| `src/cards.ts` | Memory suggestions and delegated page reviews. Pi proposes, the user approves, and a Lifecycle job checks the source before and after a review. |
| `src/codemode.ts` | Read-only Code Mode in a fresh Dynamic Worker with no outbound network or host bindings. Only personal search, page and to-do reads cross the boundary. |
| `src/ops.ts` | Every operation, with the role check in D1 before it touches a Space. The MCP tools and the JSON API both call these. |
| `src/space.ts` | The `Space` Durable Object, one per Space: the single writer. Pages live in its SQLite (with FTS5 search), and it commits them to the Space's Artifacts repo in batches. |
| `src/git.ts`, `src/memory-fs.ts` | isomorphic-git on an in-memory filesystem, because the Artifacts binding can't write files. The clone stays warm in the Durable Object. |
| `src/format.ts` | The page format ([spec/page-format.md](../spec/page-format.md)). |
| D1 (`migrations/`) | Users, Spaces and memberships (`owner`, `editor`, `viewer`). |
| R2 | Attachments, at `spaces/<spaceId>/att/<attId>/<filename>`. |
| Artifacts | One repo per Space: `u-<id>` for a personal Space, `t-<id>` for a Team Space. Pages are `pages/<path>.md`; archived pages move to `archive/<path>.md`. |

### Personal access and persistence

Native clients request `guillam:personal`. The Worker checks both consent and token scope on every
assistant route. Existing grants can still edit notes but must sign in again to use Chat. An ordinary
MCP grant cannot read requests, edit memory or approve a follow-up. It can still change the underlying
pages. Roll out the server and clients together and check Dynamic Workers availability on the account.

`GET /mcp/api/assistant` returns the newest 50 requests, open and 20 recent closed follow-ups, cards, memory
and the optional Monday brief. POST there with `{id,text}` to start a request; retry with the same
pair after a lost reply. `POST /mcp/api/assistant/review` accepts `propose`, `save`, `cancel`, `done`,
`accept`, `dismiss`, `memory` and `weekly`. Stale decisions return 409. Read again before deciding.
Only stable rich to-do IDs qualify for follow-ups. A change to a draft's source pauses the schedule.
Cancellation leaves the task alone. Done ticks only that task, even if it now has children.

After 30 minutes idle Pi starts a fresh context. It can recall matching requests across sessions.
Approving a verbatim quote from the request or a personal page adds a line to Memory and starts a
fresh context. Editing Memory manually also limits future recall to newer requests and retires
pending suggestions and sources for lines that changed. History is retained in the
Assistant, separate from the Space's Git history. A weekly brief compares open rich tasks with the
previous snapshot. Neither the brief nor a scheduled follow-up needs a model call.

Approve one review now or later, or two to four weekly reviews at the same Sydney time. Confirm
the ordered `pages` IDs and `weeks` count on acceptance. An older client can only approve one
page once. Each run sends Workers AI the question and up to four named personal pages (20,000
characters each), without tools, chat or Memory. A one-off requires the original content. A series
reads current content and skips missed repeats. A renamed or missing page, or an edit during
inference, stops the review. Each result can be dismissed separately. Stopping a series discards
an in-flight answer but may not avoid its charge. An interrupted call isn't retried.

Code Mode has a five-second deadline, a 100 ms CPU limit and 12 personal reads per execution.
The bridge limits aggregate data to 100,000 characters and the answer to 8,000. No writes, approvals,
memory, conversation history, credentials or external connectors are available through that bridge.

### Paid inference starts paused

`0002_ai_budget.sql` adds two empty tables. No row in `ai_budget`, or a zero limit, stops new
model calls. The deployment shares one cumulative ceiling across people, Chat, tool loops and
scheduled reviews. It never resets on restart, redeploy or a calendar boundary. The ordinary
local server uses its own D1. The isolated synthetic trial keeps its separate attempt cap.

With spending approval, use the D1 admin console or CLI to set the **total** in US cents,
binding `?1` to the approved integer. The app and MCP cannot change it.

```sql
INSERT INTO ai_budget (id, limit_cents) VALUES (1, ?1)
ON CONFLICT(id) DO UPDATE SET limit_cents = excluded.limit_cents;
```

Pause with `UPDATE ai_budget SET limit_cents = 0 WHERE id = 1`. This does not recall an in-flight
request. A review blocked when due stops its series. Notes, sync, manual reminders and Monday
briefs keep working. Check outstanding reservations and conservatively accounted usage with:

```sql
SELECT settled, count(*) AS calls, sum(nanos) / 1e9 AS usd FROM ai_calls GROUP BY settled;
```

`src/inference.ts` reserves US$0.319488 before each call in one conditional write. That covers
1,048,576 input and 4,096 output tokens at the pinned model's [published rates](https://developers.cloudflare.com/workers-ai/models/deepseek-v4.1-flash-1214/).
On a valid final usage report it retains the token cost at uncached rates (`settled = 1`).
Unknown outcomes keep the full reservation. Less than one reservation remaining stops new calls.
This limits inference at those rates, not the total Cloudflare invoice. Recheck pricing before changing
the limit or model. Do not clear the ledger to resume work.

### Commit batching

Edits apply to the Space at once, so every reader sees them. Each author's edits stay pending
until one of these commits them (thresholds are in `COMMIT_POLICY` in `cloudflare.config.ts`):

- **pause**: no edits from that author for 2 minutes;
- **size**: the author's pending changes reach 2 KB of changed block text or 20 changed blocks;
- **age**: the oldest pending change is 10 minutes old;
- **explicit**: the `save_version` tool, whose message becomes the commit subject;
- **handoff**: another author edits a file this author has pending. This author's changes are
  sealed as their own version first, so a commit never mixes authors.

A version is sealed (its files and message copied into the Space's SQLite) before it is pushed to
Artifacts. Sealed versions push in order and are retried, so an edit never waits for a push or
fails because of one.

Every commit carries `Notes-Trigger` and `Notes-Size` trailers and is logged
(`{"event":"commit",…}`), and the Space keeps a table of recent commits, to tune the thresholds.

### MCP tools

Spaces: `list_spaces`, `create_team_space`, `list_members`, `add_member`, `remove_member`.
Pages: `list_pages`, `read_page`, `create_page`, `update_page` (whole Markdown, or block edits by
ID: replace, insert, delete, move), `move_page` (with the pages under it), `archive_page`.
To-dos: `list_todos` (from every page, grouped by Space and page), `add_todo`, `set_todo`
(tick, notes, what it's under). They live only on pages, as `todo` blocks or Markdown task items
(`src/todos.ts`). Notes and nesting need a rich page, so a simple one is converted.
Search and history: `search` (one Space or all), `page_history`, `restore_page`, `save_version`.
Attachments: `attach_file` (base64, up to 5 MB), `create_upload` (a signed PUT URL, up to
100 MB), `list_attachments`, `get_attachment` (returns small images and text inline, plus a
signed download URL). Pass `"personal"` as the Space for your own.

## Developing

In an orb, `.agents/setup` installs dependencies, generates the binding types and writes
`.dev.vars`, and `.amp/services.yaml` runs the dev server (`amp orb services ensure`). Elsewhere:

```sh
bun install
bun run types
cp .dev.vars.example .dev.vars   # then fill in URL_SIGNING_KEY (any 32 random bytes, base64)
bun run dev                      # cf dev on http://localhost:5173, then applies migrations/ to local D1
```

The assistant's model runs on Workers AI, which has no local version. To use it from `cf dev`,
sign in with `bun run cf-login -- --scopes ai` and start with `NOTES_AI=1 bun run dev`; it's
billed as in production and requires a local D1 budget (above). The tests
use a scripted stand-in (`test/worker.ts`).

For a paid pre-release check, stop the ordinary dev server and use the same AI login with
`NOTES_AI_TRIAL=1 bun run dev`. This selects one synthetic user and isolated local storage in
`.cloudflare/ai-trial`. Check `bun scripts/trial.ts --usage` first. Only with spending approval,
run `bun scripts/trial.ts --approve-synthetic-review` once. It creates fictional data, approves
one two-page review and a memory quote, corrects the quote, checks citations and misleading
instructions, retries a nested task, then checks Undo and ambiguous and repeated reminders.

Pi and background reviews share 50 attempts, including errors, at most 4,096 output tokens each.
At [published rates](https://developers.cloudflare.com/workers-ai/models/deepseek-v4.1-flash-1214/)
the full-context reservation totals US$15.9744. Report token estimates separately from billing;
missing usage stays unknown. Keep this user and storage across restarts. Replacing either resets
the counter. Never use `NOTES_AI=1` to resume the trial: ordinary development uses a different ledger.

Pi's stored conversations can't be read by an older Pi, so after a deploy that upgrades `agents`
or `@earendil-works/*`, fix forward instead of rolling back.

`bun run dev` is `cf dev` with local D1, R2, KV, Durable Objects and Artifacts, plus one step:
once it answers, `scripts/migrate-local.ts` applies new migrations to the local D1, because
`cf d1 migrations apply --local` only accepts a real database UUID.

Locally there's no Access: `DEV_LOGIN_EMAIL` in `.dev.vars` signs you in on `/authorize`. To try it
from Amp or Claude Code in the same machine, add `http://localhost:5173/mcp` as an HTTP MCP server.

- `bun check` typechecks (run `bun run types` after changing `cloudflare.config.ts`).
- `bun test` runs the format fixtures and the end-to-end tests, which build the Worker and run it
  in Miniflare with local Artifacts (a real git server, so it needs `git`): OAuth sign-in, every
  tool over MCP, commit batching, two authors, and a `git clone` of the result.

## Deploying

The live deployment is `https://notes.mylescarrick.workers.dev`. Its values are Amp project
environment variables on `mylescarrick/notes`, so every orb has them; never commit them:

| Variable | Value |
| --- | --- |
| `NOTES_PUBLIC_URL` | The Worker's origin |
| `NOTES_ACCESS_TEAM_DOMAIN` | `https://<team>.cloudflareaccess.com` |
| `NOTES_ACCESS_AUD` | The Access application's audience (AUD) tag |
| `NOTES_ACCESS_EMAILS` | Who may sign in, comma-separated |

`cloudflare.config.ts` uses them only when `NOTES_DEPLOY=1`, which `bun run deploy` sets, so
`cf dev` and the tests always get the local placeholders.

Normally a release deploys (below). To deploy a change by hand:

1. `bun run cf-login`, and approve at the link it prints, which has the code filled in (in an orb
   it exits 75; rerun it after approving).
2. Apply new migrations, if any: `env -u CLOUDFLARE_API_TOKEN bunx cf d1 list`, then
   `env -u CLOUDFLARE_API_TOKEN bunx cf d1 migrations apply <database-id>`.
3. `bun run deploy`. It refuses to deploy unless all four variables are set.
4. `bun run cf-login -- --logout`, once the whole sequence of work is done. Keep the login until
   then, so the next deploy or check doesn't need another approval.

`URL_SIGNING_KEY` is a Worker secret that only signs 15-minute attachment links. Nobody keeps a
copy; if it's ever needed again (a new deployment, or a rotation), generate 32 random bytes,
base64, and pass it once with `bun run deploy -- --secrets-file <file>` or
`env -u CLOUDFLARE_API_TOKEN bunx cf workers secrets update URL_SIGNING_KEY --worker notes`,
then delete the file. Rotating it only breaks links issued in the last 15 minutes.

### Deploying from a tag

Pushing a `v*` tag to the GitHub mirror runs `.github/workflows/release.yml`. CI, the version
check, the Mac build and a **draft** release must succeed before deployment. Only the newest
tag applies D1 migrations and runs `bun run deploy -- --quiet` with the production token.
The job checks the live revision with AI and Worker Loader bound and expects 401 from the private
API without credentials. If a job fails, fix it and rerun failed jobs. Keep the release in draft.

Before publishing, check notes sync on an old grant and sign in again on the new Mac client.
With an approved budget, compare two sample pages through Code Mode and check an approved review
arrives once with the apps closed. Verify the ledger, then publish the draft with approval.
Upgrade Mac before adding task notes, then distribute through internal TestFlight. If AI fails,
pause it instead of reverting to a server that cannot protect the new task notes.

Its values live in the repository's `production` environment (Settings → Environments), which
admits only `v*` tags. The token must be a secret; the rest may be secrets or variables, but
only secrets are masked in the public logs:

| Name | Value |
| --- | --- |
| `CLOUDFLARE_API_TOKEN` | A custom API token, below |
| `CLOUDFLARE_ACCOUNT_ID` | The account Notes runs in |
| `NOTES_PUBLIC_URL`, `NOTES_ACCESS_TEAM_DOMAIN`, `NOTES_ACCESS_AUD`, `NOTES_ACCESS_EMAILS` | As in the Amp project |

The token (My Profile → API Tokens → Create Custom Token) matches the `deploy` login's scopes:
Account Settings Read, edit access to the `notes` Worker itself (Workers Scripts Edit is
deprecated), D1 Edit, Workers R2 Storage Edit, Workers KV Storage Edit and Artifacts Edit, for
this one account only. It can't touch Access, DNS or other
accounts. Give it an expiry and replace it before then; if it leaks, roll it in the dashboard.

### A new deployment from scratch

1. `bun run cf-login -- --scopes access` (deploying plus Cloudflare Access).
2. `bun run deploy -- --secrets-file <file with URL_SIGNING_KEY>`, which creates D1, R2, KV and
   the Artifacts namespace `notes` (unrestricted location), then apply the migrations as above.
3. In Zero Trust, add a self-hosted Access application for `<host>/authorize` only (every other
   path must stay public: `/mcp` checks its own tokens), with the account's login methods (one-time
   PIN, Cloudflare and Passkeys today; Google needs a Google OAuth client first) and a policy that
   allows the people in `NOTES_ACCESS_EMAILS`. Set the variables above, then deploy again.
4. Connect clients to `<NOTES_PUBLIC_URL>/mcp`: a custom connector in Claude.ai, `claude mcp add
   --transport http notes <url>` in Claude Code, or a remote MCP server in Amp settings. Each
   registers itself (dynamic client registration) and opens `/authorize` to sign in.
