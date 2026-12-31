/**
 * Runs Cloudflare commands through the `cf` CLI with the owner's own OAuth
 * login, so deploying Notes needs no long-lived API token. The shell's
 * CLOUDFLARE_API_TOKEN is removed first, because cf prefers it over the
 * login. Scripts call `ensureCfLogin` first, which signs in when there is no
 * login, when it doesn't cover the chosen scope set, or when it isn't one of
 * the sets below. Keep the login for a whole sequence of work, then revoke it:
 * `bun run cf-login -- --logout`.
 *
 * Adapted from mylescarrick/portona-deploy scripts/lib/cf.ts, itself from
 * mylescarrick/outlearn26.
 */
import { execFile, execFileSync, spawn } from "node:child_process"
import { existsSync, openSync, readFileSync, rmSync, writeFileSync } from "node:fs"
import { homedir } from "node:os"
import { join } from "node:path"
import { fileURLToPath } from "node:url"

/** Exit code meaning "a person must act, then rerun" (EX_TEMPFAIL). */
export const USER_ACTION_EXIT_CODE = 75

// cf asks for about 477 scopes when given none, including API-token
// creation, so the login names its own, in named sets: what a task needs and
// nothing else. OAuth scopes cover a whole product, not single resources:
// workers-scripts.write reaches every Worker in the account, and
// access-app.write every Access application; the person's Cloudflare role
// still applies.
const DEPLOY_SCOPES = [
  // cf auth whoami, account lookup, and a refresh token
  "user:read",
  "account:read",
  "offline",
  // Uploading the Worker (with its Space Durable Object), its secrets and
  // settings, and its workers.dev route
  "workers-scripts.read",
  "workers-scripts.write",
  // Creating the D1 database and applying migrations
  "d1.metadata_read",
  "d1.write",
  // Creating the attachments bucket
  "workers-r2.read",
  "workers-r2.write",
  // Creating the OAuth KV namespace
  "workers-kv-storage.read",
  "workers-kv-storage.write",
  // The Artifacts namespace that holds each Space's repo
  "artifacts.read",
  "artifacts.write",
]

export const SCOPE_SETS = {
  // Deploying Notes: the default.
  deploy: DEPLOY_SCOPES,
  // Deploying, plus setting up Cloudflare Access in front of /authorize.
  access: [
    ...DEPLOY_SCOPES,
    // The team domain and its MFA (passkey) settings, and the login methods
    // a policy can require, such as the email one-time PIN
    "access-org.read",
    "access-org.write",
    "access-idp.read",
    "access-idp.write",
    // The Access application on /authorize, and its allow policy
    "access-app.read",
    "access-app.write",
    "access-policy.read",
    "access-policy.write",
  ],
  // Deploying, plus reading the Workers' logs and live tail, for debugging.
  debug: [...DEPLOY_SCOPES, "workers-observability.read", "workers-tail.read"],
  // Deploying, plus calling Workers AI (by way of AI Gateway) from `cf dev`,
  // to try the assistant with its real model.
  ai: [...DEPLOY_SCOPES, "ai.read", "ai.write", "aig.run"],
} as const satisfies Record<string, ReadonlyArray<string>>
export type ScopeSet = keyof typeof SCOPE_SETS

// The repo-pinned cf, run from the home directory: cf evaluates the nearest
// cloudflare.config.ts even for account commands.
const CF = fileURLToPath(new URL("../../node_modules/.bin/cf", import.meta.url))
const CWD = homedir()

const pendingLoginPath = (extension: "json" | "log") =>
  join(homedir(), `.notes-cf-login.${extension}`)

type PendingLogin = {
  url: string
  code: string
  expiresAt: string
  pid: number
  scopeSet: ScopeSet
}

/**
 * Signs in to cf when there is no login. The login is the developer's own,
 * kept in their home directory; an orb asks once per new orb.
 *
 * In a terminal it prints a Cloudflare link and code and waits up to five
 * minutes for approval. In an orb nobody watches the terminal, so it hands
 * off instead: the device login keeps waiting in the background, the link
 * and code are printed on an `ACTION REQUIRED` line, and the script exits
 * with USER_ACTION_EXIT_CODE. The agent shows them to the user and reruns
 * the command once they approve; a rerun before then repeats the same code.
 */
export async function ensureCfLogin({
  handoff = Boolean(process.env.AMP_ORB),
  scopeSet = "deploy",
}: {
  handoff?: boolean
  scopeSet?: ScopeSet
} = {}): Promise<void> {
  if (await cfLoggedIn(scopeSet)) {
    rmSync(pendingLoginPath("json"), { force: true })
    return
  }
  const { CLOUDFLARE_API_TOKEN: _token, ...env } = process.env
  if (!handoff) {
    console.log("\nSign in to Cloudflare: open the link below, enter the code, and approve.")
    execFileSync(CF, loginArgs(scopeSet), {
      cwd: CWD,
      env,
      stdio: ["ignore", "inherit", "inherit"],
    })
    if (!(await cfLoggedIn(scopeSet))) throw new Error("Cloudflare sign-in did not complete")
    return
  }
  const pending = readPendingLogin(scopeSet) ?? (await startDeviceLogin(env, scopeSet))
  const expires = new Date(pending.expiresAt)
  console.log(
    [
      "",
      `ACTION REQUIRED cloudflare-login url=${pending.url} code=${pending.code} expires=${pending.expiresAt}`,
      `Sign in to Cloudflare (${scopeSet} scopes): open the link, which has the code filled in, and approve.`,
      `  Link: ${pending.url}`,
      `  Code: ${pending.code}`,
      `  Expires: ${expires.toLocaleTimeString("en-AU", { timeZone: "Australia/Sydney" })} Sydney (${Math.max(0, Math.round((expires.getTime() - Date.now()) / 60_000))} min)`,
      "Then rerun this command. Agents: show the link and code to the user now.",
    ].join("\n"),
  )
  process.exit(USER_ACTION_EXIT_CODE)
}

/** Revokes the login at Cloudflare and removes it from this machine. */
export async function cfLogout(): Promise<void> {
  await cf("auth logout")
  rmSync(pendingLoginPath("json"), { force: true })
}

function loginArgs(scopeSet: ScopeSet) {
  // --force replaces an existing login whose scopes differ.
  return ["auth", "login", "--force", "--no-browser", "--scopes", ...SCOPE_SETS[scopeSet]]
}

/**
 * Logged in with exactly the scopes of a set above that covers this one, so
 * `debug` also deploys. A login holding other scopes, such as one made with
 * cf's broad defaults, signs in again.
 */
async function cfLoggedIn(scopeSet: ScopeSet) {
  const whoami = await cf<{ authenticated?: boolean } | undefined>("auth whoami").catch(() => null)
  if (whoami?.authenticated !== true) return false
  const granted = await grantedScopes()
  // An unreadable table (cf changed its output) stops rather than trusting a
  // login whose scopes could be cf's broad defaults.
  if (granted.size === 0) {
    throw new Error(
      "Could not read the login's scopes from `cf auth scopes --all`, so it isn't used. " +
        "Revoke it with `bun run cf-login -- --logout`; if this repeats, cf's output changed " +
        "and grantedScopes in scripts/lib/cf.ts needs updating.",
    )
  }
  // cf names scopes `user:read` or `access-app.read`; the table shows both
  // as "<name>  read, write". It never lists `offline`.
  const listed = (set: ScopeSet) =>
    SCOPE_SETS[set].filter((s) => s !== "offline").map((s) => s.replace(":", "."))
  const covers = listed(scopeSet).every((s) => granted.has(s))
  const ours = (Object.keys(SCOPE_SETS) as Array<ScopeSet>).some((set) => {
    const scopes = listed(set)
    return scopes.length === granted.size && scopes.every((s) => granted.has(s))
  })
  return covers && ours
}

/** Granted scopes from `cf auth scopes --all`, which has no JSON output. */
async function grantedScopes() {
  const table = await cf<string>("auth scopes", { flags: { all: true } }).catch(() => "")
  const scopes = new Set<string>()
  for (const [, name, permissions] of String(table).matchAll(/^ {2}(\S+) {2,}(\S.*)$/gm)) {
    for (const permission of permissions!.split(", ")) scopes.add(`${name}.${permission.trim()}`)
  }
  return scopes
}

/** A login for the same scope set still waiting for approval, so a rerun repeats its code. */
function readPendingLogin(scopeSet: ScopeSet): PendingLogin | undefined {
  const file = pendingLoginPath("json")
  if (!existsSync(file)) return
  const pending = JSON.parse(readFileSync(file, "utf8")) as PendingLogin
  if (pending.scopeSet !== scopeSet) return
  const alive = (() => {
    try {
      process.kill(pending.pid, 0)
      return true
    } catch {
      return false
    }
  })()
  // Leave a margin so the user is not handed a code about to expire.
  return alive && new Date(pending.expiresAt).getTime() - Date.now() > 30_000 ? pending : undefined
}

async function startDeviceLogin(env: NodeJS.ProcessEnv, scopeSet: ScopeSet): Promise<PendingLogin> {
  const logFile = pendingLoginPath("log")
  const log = openSync(logFile, "w")
  const child = spawn(CF, loginArgs(scopeSet), {
    cwd: CWD,
    env,
    detached: true,
    stdio: ["ignore", log, log],
  })
  child.unref()
  const startedAt = Date.now()
  while (Date.now() - startedAt < 30_000) {
    await new Promise((done) => setTimeout(done, 250))
    const output = readFileSync(logFile, "utf8")
    const page = output.match(/https:\/\/\S+\/device\S*/)?.[0]
    const code = output.match(/enter the code:\s+(\S+)/)?.[1]
    if (page && code && child.pid) {
      // cf opens this link in a browser itself but prints only the bare one.
      const url = new URL(page)
      url.searchParams.set("user_code", code)
      const minutes = Number(output.match(/You have (\d+) minutes/)?.[1] ?? 5)
      const pending = {
        url: url.href,
        code,
        expiresAt: new Date(startedAt + minutes * 60_000).toISOString(),
        pid: child.pid,
        scopeSet,
      }
      writeFileSync(pendingLoginPath("json"), JSON.stringify(pending))
      return pending
    }
    if (child.exitCode !== null) break
  }
  throw new Error(`cf sign-in did not print a device code. Output: ${logFile}`)
}

type CfOptions = {
  /** Positional arguments, such as an application or record ID. */
  args?: string[]
  /** Query flags, named like the API parameter with `.` and `_` as `-`. */
  flags?: Record<string, string | number | boolean | undefined>
  /** Request body, sent with --body. */
  body?: unknown
  account?: string
  zone?: string
}

export function cf<T = unknown>(
  command: string,
  { args = [], flags = {}, body, account, zone }: CfOptions = {},
): Promise<T> {
  const argv = [
    ...command.split(" "),
    ...args,
    ...Object.entries(flags).flatMap(([name, value]) =>
      value === undefined ? [] : [`--${name}=${value}`],
    ),
    ...(zone ? ["--zone", zone] : []),
    ...(body === undefined ? [] : ["--body", JSON.stringify(body)]),
    // Deletes otherwise ask for confirmation, which a script answers "Aborted."
    ...(command.endsWith(" delete") && !command.startsWith("auth ") ? ["--force"] : []),
  ]
  const { CLOUDFLARE_API_TOKEN: _token, ...env } = process.env
  if (account) env.CLOUDFLARE_ACCOUNT_ID = account
  return new Promise((resolve, reject) => {
    execFile(CF, argv, { cwd: CWD, env, maxBuffer: 64 * 1024 * 1024 }, (error, stdout, stderr) => {
      if (error) {
        const hint = /not logged in|auth login/i.test(stderr)
          ? "\nSign in first: bun run cf-login"
          : ""
        reject(new Error(`cf ${command} ${args.join(" ")} failed:\n${stderr}${hint}`))
        return
      }
      const text = stdout.trim()
      if (!text) return resolve(undefined as T)
      try {
        resolve(JSON.parse(text) as T)
      } catch {
        resolve(text as T)
      }
    })
  })
}
