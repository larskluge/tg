# Architecture

How `tg` works as built, one file per area. The rules every change keeps, the layout and the
everyday commands are in [AGENTS.md](../../AGENTS.md); the contracts other programs read (the CLI's
output, the serve protocol, a message's `text`, reactions) are in the [README](../../README.md) and
`docs/specs/2026-05-22-serve-design.md`.

Each section says where its TDLib facts come from (TDLib's source at a named commit, `td_api.tl`,
or a measurement) and at which version; the reaction poll's are to be checked again when tdlib-rs
moves to another TDLib.

- [history.md](history.md): `getChatHistory`'s quirk and offsets, walking forward
  (`sync --oldest-first`), `getChatMessageByDate`'s direction, and a deleted private chat
  (`sync --report-deleted`).
- [chats.md](chats.md): a channel is a supergroup with `is_channel`; listing every chat
  (`--all`); deleting a private chat (`delete_chat`).
- [messages.md](messages.md): a message's `text` and its caption, its `marks`, a shared
  contact's usernames, a poll's options and new votes, a message's album, and `reply_to`.
- [sending.md](sending.md): TDLib's HTML and MarkdownV2 parse modes, an explicit `null`,
  attachments, waiting for an upload, a partial album, one file, a video or an audio
  file, and a voice note.
- [serve.md](serve.md): subscriptions (`subscribe`, `tg stream`), uploads, users' profiles
  (`user_profile`, `user`), the read socket, reporting, blocking and leaving (`report_chat`,
  `block`, `leave_chat`), its own faults (`TG_FAULTS_URL`), what TDLib keeps of its files
  (`TG_FILES_MAX_MIB`), and serve request strictness.
- [reactions.md](reactions.md): listing, ringing and sending reactions, and the reaction poll.

The notes behind the tests that talk to a real TDLib are in
[docs/build-and-test.md](../build-and-test.md).
