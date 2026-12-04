# Notes

A notes tool with Personal and Team Spaces, built to learn Cloudflare Artifacts and other
Cloudflare primitives. Slice 1 is a remote MCP server for Claude.ai, Claude Code and Amp; slice 2 is a
native macOS app in [Rune](https://github.com/anomalyco/rune).

- `server/`: the Worker (Bun, TypeScript, the `cf` CLI). See [server/README.md](server/README.md).
- `app/`: the macOS app in Rune (block editing so far), in the root Cargo workspace. See
  [app/README.md](app/README.md).
- `spec/`: the page format ([spec/page-format.md](spec/page-format.md)) and the fixtures that
  every parser (the server's, and later the app's) is tested against.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option.
