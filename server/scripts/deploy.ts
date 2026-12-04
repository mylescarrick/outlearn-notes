/**
 * Deploys the Worker with the deployment's values, from the environment (the
 * Amp project's environment variables). Refuses to deploy without all of them,
 * so a deploy never ships the local placeholders. Signs in first with the
 * scoped login (scripts/lib/cf.ts); revoke it afterwards with
 * `bun run cf-login -- --logout`.
 *
 *   bun run deploy [-- <cf deploy flags>]
 */
import { spawnSync } from "node:child_process"
import { fileURLToPath } from "node:url"
import { ensureCfLogin } from "./lib/cf"

const REQUIRED = [
  "NOTES_PUBLIC_URL",
  "NOTES_ACCESS_TEAM_DOMAIN",
  "NOTES_ACCESS_AUD",
  "NOTES_ACCESS_EMAILS",
] as const

const missing = REQUIRED.filter((name) => !process.env[name])
if (missing.length > 0) {
  console.error(
    `Not deploying: ${missing.join(", ")} not set. They are Amp project environment variables; ` +
      'outside an orb, set them in the shell (server/README.md, "Deploying").',
  )
  process.exit(64)
}

// The release workflow deploys with the scoped API token in its GitHub
// `production` environment; everywhere else uses the login, never a token.
const ci = process.env.GITHUB_ACTIONS === "true" && Boolean(process.env.CLOUDFLARE_API_TOKEN)
if (!ci) await ensureCfLogin()
const { CLOUDFLARE_API_TOKEN: token, ...env } = process.env
if (ci) env.CLOUDFLARE_API_TOKEN = token
const cf = fileURLToPath(new URL("../node_modules/.bin/cf", import.meta.url))
const run = spawnSync(cf, ["deploy", ...process.argv.slice(2)], {
  cwd: fileURLToPath(new URL("..", import.meta.url)),
  env: { ...env, NOTES_DEPLOY: "1" },
  stdio: "inherit",
})
process.exit(run.status ?? 1)
