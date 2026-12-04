import { cloudflare } from "@cloudflare/vite-plugin"
import { defineConfig } from "vite"

// The Worker's build, which `cf build` and `cf dev` run.
export default defineConfig({
  plugins: [cloudflare()],
})
