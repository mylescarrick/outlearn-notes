import { bindings, defineConfig, exports } from "cf/config"
import type { AccessConfig, CommitPolicy } from "./src/env"

// Deployment-specific values never go in this repository. `bun run deploy`
// (scripts/deploy.ts) sets NOTES_DEPLOY=1 and passes them from the Amp
// project's environment variables (see README, "Deploying"). Everything else,
// `cf dev` and the tests included, gets the local placeholders below, where
// the dev login stands in for Cloudflare Access.
const deploy: Record<string, string | undefined> =
  process.env.NOTES_DEPLOY === "1" ? process.env : {}
const trial = process.env.NOTES_DEPLOY !== "1" && process.env.NOTES_AI_TRIAL === "1"

export default defineConfig({
  worker: {
    name: "notes",
    compatibilityDate: "2026-11-23",
    compatibilityFlags: ["nodejs_compat"],
    entrypoint: "./src/server.ts",
    // Requests and errors, to diagnose a live fault. Without query strings:
    // they carry sign-in state and the signatures on file links.
    observability: { enabled: true, redactQueryString: true },
    exports: {
      Space: exports.durableObject({ storage: "sqlite" }),
      Assistant: exports.durableObject({ storage: "sqlite" }),
    },
    env: {
      DB: bindings.d1({ name: "notes" }),
      ATTACHMENTS: bindings.r2({ name: "notes-attachments" }),
      ARTIFACTS: bindings.artifacts({ namespace: "notes", dev: { remote: false } }),
      OAUTH_KV: bindings.kv(),
      SPACE: bindings.durableObject({ worker: "notes", exportName: "Space" }),
      // One per user, named by user ID (src/assistant.ts).
      ASSISTANT: bindings.durableObject({ worker: "notes", exportName: "Assistant" }),
      // A fresh, network-isolated Worker for each Code Mode call (src/codemode.ts).
      LOADER: bindings.workerLoader(),
      // The assistant's models. Workers AI has no local version and `cf dev`
      // won't start with it signed out, so locally it takes NOTES_AI=1 and a
      // login (README, "Developing"). Without it the assistant can't answer.
      ...(deploy.NOTES_PUBLIC_URL || process.env.NOTES_AI === "1" || trial
        ? { AI: bindings.ai({ dev: { remote: true } }) }
        : {}),
      // This Worker's public origin; /mcp on it is the OAuth protected resource.
      PUBLIC_URL: bindings.text(deploy.NOTES_PUBLIC_URL ?? "http://localhost:5173"),
      RELEASE_REVISION: bindings.text(deploy.GITHUB_SHA ?? ""),
      ACCESS: bindings.json({
        teamDomain: deploy.NOTES_ACCESS_TEAM_DOMAIN ?? "https://example.cloudflareaccess.com",
        audience: deploy.NOTES_ACCESS_AUD ?? "example-access-aud-tag",
        emails: (deploy.NOTES_ACCESS_EMAILS ?? "you@example.com").toLowerCase().split(","),
      } satisfies AccessConfig),
      // Commit batching thresholds for each Space (see src/space.ts).
      COMMIT_POLICY: bindings.json({
        pauseMs: 120_000,
        maxAgeMs: 600_000,
        maxBytes: 2048,
        maxBlocks: 20,
      } satisfies CommitPolicy),
      // Signs short-lived attachment download and upload URLs. 32 random bytes, base64.
      URL_SIGNING_KEY: bindings.secret(),
      // Local only, in .dev.vars: signs in as this email without Access. Not
      // declared for a deploy, and src/auth.ts also ignores it unless
      // PUBLIC_URL is on localhost.
      ...(deploy.NOTES_PUBLIC_URL
        ? {}
        : trial
          ? {
              // Vite excludes config dependencies from the Worker module graph.
              DEV_LOGIN_EMAIL: bindings.text("guillam-trial@example.invalid"),
              AI_TRIAL: bindings.text("1"),
            }
          : { DEV_LOGIN_EMAIL: bindings.secret() }),
    },
  },
})
