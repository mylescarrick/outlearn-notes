/**
 * `bun run dev`: starts `cf dev` on http://localhost:5173 with local D1, R2,
 * KV, Durable Objects and Artifacts, then applies migrations/ to the local
 * D1 once it answers, so a fresh checkout works without a separate step.
 * Exits with cf dev's status and passes signals on to it.
 */
import { spawn, spawnSync } from "node:child_process"
import { fileURLToPath } from "node:url"

const pkg = fileURLToPath(new URL("..", import.meta.url))
const cf = fileURLToPath(new URL("../node_modules/.bin/cf", import.meta.url))
const url = process.env.DEV_URL ?? "http://localhost:5173"

const dev = spawn(cf, ["dev", ...process.argv.slice(2)], { cwd: pkg, stdio: "inherit" })
for (const signal of ["SIGINT", "SIGTERM"] as const) process.on(signal, () => dev.kill(signal))
dev.on("exit", (code, signal) => process.exit(code ?? (signal ? 1 : 0)))

for (let i = 0; i < 120; i++) {
  if (dev.exitCode !== null) break
  const up = await fetch(`${url}/cdn-cgi/local/explorer/api/d1/database`).then(
    (r) => r.ok,
    () => false,
  )
  if (up) {
    const migrate = spawnSync("bun", ["scripts/migrate-local.ts"], { cwd: pkg, stdio: "inherit" })
    if (migrate.status !== 0) console.error("Local migrations failed; see above.")
    break
  }
  await new Promise((done) => setTimeout(done, 500))
}
