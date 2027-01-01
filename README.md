# Guillam Personal

Guillam keeps your notes, to-dos and personal assistant together on iPhone, iPad and Mac. Capture work
offline on iPhone or iPad, ask about your pages and review what needs you on any device. The
assistant uses only your Personal Space. Team Spaces and the MCP connector still work as before.

For example, add “Check the ferry booking” on a rich page. Ask Guillam to bring it back on Thursday
at 2pm. Check the date and save the proposal. If you tick the task on its page, the follow-up closes.
If the wording changes, Guillam asks you to review it. Follow-ups appear in the apps, without a
push notification. Drafts stay private and nothing sends mail.

- `server/`: the Worker (Bun, TypeScript, the `cf` CLI). See [server/README.md](server/README.md).
- `app/`: the [Rune](https://github.com/anomalyco/rune) apps, in the root Cargo workspace. See
  [app/README.md](app/README.md).
- `spec/`: the page format ([spec/page-format.md](spec/page-format.md)) and the fixtures that
  every parser (the server's, and later the app's) is tested against.

Upgrading from Notes? Finish syncing and let pending Ask requests finish before the server upgrade.
Replace Notes on Mac before adding to-do notes. Update the iOS app in place, without deleting it.
Keep the same server address. Sign out and back in on each updated device to grant personal access.
Older apps can still sync notes but cannot use Chat or Undo on the new server.
The bundle identifier, Keychain service, Worker name, page formats and `NOTES_*` variables are unchanged.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT)
at your option.
