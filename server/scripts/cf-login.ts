/**
 * Signs in to cf with one of the scope sets in scripts/lib/cf.ts, or revokes
 * the login.
 *
 *   bun run cf-login                     deploy scopes: Workers, D1, R2, KV and Artifacts
 *   bun run cf-login -- --scopes access  also Cloudflare Access (apps, policies)
 *   bun run cf-login -- --scopes debug   also reading Workers logs
 *   bun run cf-login -- --scopes ai      also calling Workers AI from cf dev
 *   bun run cf-login -- --logout         revoke it when the whole sequence of work is done
 */
import { parseArgs } from "node:util"
import { cfLogout, ensureCfLogin, SCOPE_SETS, type ScopeSet } from "./lib/cf"

const { values } = parseArgs({
  options: {
    logout: { type: "boolean", default: false },
    scopes: { type: "string", default: "deploy" },
  },
})

if (values.logout) {
  await cfLogout()
  console.log("Signed out of Cloudflare and revoked the login.")
} else {
  if (!Object.hasOwn(SCOPE_SETS, values.scopes)) {
    console.error(
      `Unknown scope set "${values.scopes}": use ${Object.keys(SCOPE_SETS).join(" or ")}`,
    )
    process.exit(64)
  }
  const scopeSet = values.scopes as ScopeSet
  await ensureCfLogin({ scopeSet })
  console.log(
    [
      `Signed in to Cloudflare with the ${scopeSet} scopes. Run commands with it as:`,
      "  env -u CLOUDFLARE_API_TOKEN bunx --no-install cf <command>",
      "Keep it for the whole sequence of work, then: bun run cf-login -- --logout",
    ].join("\n"),
  )
}
