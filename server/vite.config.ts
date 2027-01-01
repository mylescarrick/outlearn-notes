import { cloudflare } from "@cloudflare/vite-plugin"
import { defineConfig } from "vite"

// The Worker's build, which `cf build` and `cf dev` run.
export default defineConfig({
  plugins: [
    cloudflare(
      process.env.NOTES_AI_TRIAL === "1"
        ? {
            // Never let a local test wake jobs or read pages from the normal dev database.
            persistState: { path: ".cloudflare/ai-trial" },
          }
        : {},
    ),
  ],
})
