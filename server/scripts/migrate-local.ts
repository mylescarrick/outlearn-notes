import { Glob } from "bun"
import { join } from "node:path"

// Applies migrations/*.sql to `cf dev`'s local D1 through its Local Explorer
// API, recording each in local_migrations so it runs once. `cf d1 migrations
// apply --local` only takes a real database UUID, which a local-only
// database doesn't have. `bun run dev` runs it once cf dev is up.

const explorer = `${process.env.DEV_URL ?? "http://localhost:5173"}/cdn-cgi/local/explorer/api`
const pkg = join(import.meta.dir, "..")

const query = async (body: unknown) => {
  const response = await fetch(`${explorer}/d1/database/DB-notes/raw`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  })
  const json = (await response.json()) as {
    success: boolean
    errors: unknown
    result: Array<{ results: { rows: Array<Array<unknown>> } }>
  }
  if (!json.success) throw new Error(JSON.stringify(json.errors))
  return json.result
}

await query({
  sql: "CREATE TABLE IF NOT EXISTS local_migrations (name TEXT PRIMARY KEY, applied_at TEXT NOT NULL)",
})
const applied = new Set(
  (await query({ sql: "SELECT name FROM local_migrations" }))[0]!.results.rows.map((r) => r[0]),
)
for (const file of [...new Glob("migrations/*.sql").scanSync({ cwd: pkg })].sort()) {
  const name = file.split("/").pop()!
  if (applied.has(name)) continue
  const sql = (await Bun.file(join(pkg, file)).text()).replace(/--.*$/gm, "")
  const statements = sql
    .split(";")
    .filter((s) => s.trim())
    .map((s) => ({ sql: s }))
  await query({
    batch: [
      ...statements,
      {
        sql: "INSERT INTO local_migrations (name, applied_at) VALUES (?, datetime('now'))",
        params: [name],
      },
    ],
  })
  console.log(`applied ${name}`)
}
