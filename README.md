# Notes

A notes tool with Personal and Team Spaces, built to learn Cloudflare Artifacts and other
Cloudflare primitives. Slice 1 is a remote MCP server for Claude.ai, Claude Code and Amp; a native
macOS app in [Rune](https://github.com/anomalyco/rune) comes later.

- `server/`: the Worker (Bun, TypeScript, the `cf` CLI). See [server/README.md](server/README.md).
- `spec/`: the page format ([spec/page-format.md](spec/page-format.md)) and the fixtures that
  every parser (the server's, and later the app's) is tested against.
