# `tg serve`

The serve socket's live events and its requests. The rules every change keeps are in
[AGENTS.md](../../AGENTS.md); this file is how it works as built.

**Subscriptions (`subscribe` / `tg stream`, since 0.11.0):** the frames, names and exit codes
are a contract with Mycelium's Telegram consumer (its spec:
`docs/specs/2026-09-30-realtime-message-streaming-design.md` in mycelium) and are documented in
`docs/specs/2026-05-22-serve-design.md` → *Event frames*. What the code relies on:

- **A subscription never takes the client lock.** `serve::run` takes the update channel
  (`TdLibClient::updates()`) before the client goes behind its mutex and hands each connection
  a `Subscriptions`. `handle_connection` answers `subscribe` itself, so `serve::dispatch` never
  sees it (it refuses the command outright if called directly). Pinned by
  `subscribe_acks_then_streams_events_without_the_client_lock`, which holds the lock throughout.
- **Attach, then ack.** The broadcast receiver is created before the ack is written, so nothing
  after the ack can be missed.
- **Shutdown ends subscriptions first**, through a `watch` switch. A subscription never ends on
  its own, so without it every live subscriber held the drain for its full 5 s, on top of
  TDLib's close. Measured locally with one subscriber: `tg serve` stops in 2.1 s.
- **The peer's close is read, not written.** A subscription reads (and discards) the peer's
  input to see EOF, so a half-close ends it: `serve_client::stream` keeps its write half alive
  for exactly that reason. A peer that vanishes without a close is found by the heartbeat write.
- **The channel is lossy by design.** `UPDATE_CHANNEL_CAPACITY` (1024) bounds how far a
  subscriber may fall behind; past it tokio drops updates for that receiver alone, the sender
  never blocks, and the subscriber gets `lagged`. The short-lived receivers (auth, send
  confirmations) share the same channel and gain from the larger capacity.
- **Loading chats rings every chat once.** The first `chats`/`groups`/`unread` request of a
  serve session makes TDLib announce each loaded chat's last message: ~405
  `chat_last_message` frames from one `tg chats --limit 2` on 2026-09-30, and none from the
  requests after it.
- **Supergroups and channels may not ring.** TDLib's `openChat` docs: "all updates are received
  only for opened chats" in them. Only the reaction poll calls `openChat`, for a moment per
  group and interval (see **Reactions** in [reactions.md](reactions.md)), and channels never; how many synced groups ring
  in between is to be measured on the server.
- **`tg stream` has no in-process fallback**, unlike every other command: a second TDLib client
  on serve's database is the one thing it must never open. It exits 1 when serve is
  unreachable or ends the stream, and 0 when its stdout closes **or its stdin reaches EOF**.
- **Stdin's EOF is the lifetime signal under `podman exec -i`**, not stdout. Measured with
  podman 6.1.2: when the exec client goes away (reader closed, SIGTERM, SIGKILL), the process in
  the container keeps running because conmon keeps accepting its stdout, but its stdin is closed
  in every case. `serve_client::stdin_closed` reads stdin on a plain, never-joined thread:
  tokio's `stdin()` cannot be cancelled and would hold the runtime's shutdown — and so the exit
  after `tg serve closed the stream` — until stdin closed.

**Users' profiles (`user_profile` and `user`, since 0.24.0):** for Mycelium, which keeps each
Telegram account's usernames, phone number and own name, fresh by events rather than by asking
again on a clock. One shape, `user_profile::UserProfile`, for the event and the lookup, written by
`UserProfile::from_user` alone; its keys are in the README → *One user*. Read from `td_api.tl` (as
tdlib-rs 1.3.0 pins it) and TDLib's source at `11e254af` (1.8.61, `td/telegram/UserManager.cpp`),
not measured: what follows needs no account to show.

- **The one frame that is a record.** The other frames ring a doorbell; this one carries the
  profile, so Mycelium needs no `user` read per change. A frame lost to `lagged` is lost until the
  user's next change, which is why `user` exists beside it.
- **When TDLib sends `updateUser`:** before it first hands out a user's id (`td_api.tl`), so
  every load that brings users in rings for each, and whenever any field of the user changes,
  photo and emoji status included: a frame is no sign the name or a username changed.
- **`userTypeUnknown` rings nothing.** `get_user_id_object` sends a placeholder for a user it has
  no information on, the id alone with empty names (`get_update_unknown_user_object`); as a
  profile it would wipe what a consumer holds. A deleted account (`userTypeDeleted`) does ring,
  its names empty, since that is what Telegram keeps of it.
- **`getUser` reads, offline for an account that is no bot.** `UserManager::get_user` answers
  from memory or TDLib's database; only a user known from a message alone is asked of Telegram
  (`get_user_queries_`). `TdLibClient::get_user` bounds the wait at 10 s, since `tg serve` holds
  its client lock meanwhile. Unknown: 400 "User not found"; an id naming no user: 400 "Invalid user
  identifier". Both are `not_found`. It changes nothing, so it is on `serve::READ_COMMANDS`.
- **Mycelium's side.** `tests/mycelium_stream_contract.rs` reads Mycelium's stream consumer from
  `~/code/mycelium` where it is checked out and fails when the two name different events, or when
  an event tg rings would reach neither a handler nor its catch-all.

**The read socket (`TG_SERVE_READ_SOCKET`, since 0.21.0):** a second listener for readers that
must never write to a chat (Mycelium on the server, whose container parses every inbound message,
so an RCE there must not reach `send`). What the code relies on:

- **The socket decides, not the request.** `accept_until` gives each connection the
  `serve::Access` of the listener it came in on, and `handle_connection` answers a command that
  access does not allow itself, before the dispatcher or the client lock. Pinned by
  `the_read_socket_refuses_what_changes_a_chat_and_the_full_one_takes_it`, over both sockets.
- **An allowlist, `serve::READ_COMMANDS`.** A command added later is refused on the read
  socket until it is listed there; `download` is on it, since it writes into the download
  directory, never to a chat.
- **Like the full socket in everything else:** prepared before TDLib starts, bound `0600` once
  it is synced, removed at shutdown. Its path must differ from the full one's, and isolation is
  the operator's: a directory (on the server, a volume) of its own.

**Report, block and leave (`report_chat`, `block`, `leave_chat`, since 0.23.0):** Postmaster's
`report_spam`, `block_sender` and `leave_group` call them, for Tavola's New list: "Report spam,
block and delete" on a first contact, "Report and leave" on a group a stranger added the account
to. Each is one act; the caller orders them (report, then block, then `delete_chat`; report, then
leave). `delete_chat`'s contract is in the README → *`delete_chat`*; these three answer the same
way, a `code` on every answer.

```json
{"id": "1", "cmd": "report_chat", "args": {"chat_id": 555000111, "reason": "spam"}}
-> {"id": "1", "ok": true, "result": {"chat_id": 555000111, "code": "reported"}}
-> {"id": "1", "ok": true, "result": {"chat_id": 555000111, "code": "not_reportable"}}

{"id": "2", "cmd": "block", "args": {"sender_id": 555000111, "block": true}}
-> {"id": "2", "ok": true, "result": {"sender_id": 555000111, "code": "blocked"}}

{"id": "3", "cmd": "leave_chat", "args": {"chat_id": -1009876543210}}
-> {"id": "3", "ok": true, "result": {"chat_id": -1009876543210, "code": "left"}}
-> {"id": "3", "ok": false, "code": "not_a_member", "error": "leave_chat: the account is no member of chat -1009876543210, so nothing was changed"}

{"id": "4", "cmd": "block", "args": {"sender_id": 42, "block": true}}
-> {"id": "4", "ok": false, "code": "refused", "tdlib": {"code": 400, "message": "Can't block self"}, "error": "block: TDLib did not block sender 42: Can't block self"}
```

| cmd | args, all required | answers `ok: true`, in `result.code` |
|---|---|---|
| `report_chat` | `chat_id` i64; `reason`: `"spam"`, the only one | `reported`: Telegram took it. `not_reportable`: the chat shows no "Report spam" bar, nothing was reported, and TDLib was not asked. No failure: the caller goes on to block and delete |
| `block` | `sender_id` i64: a user (positive), or a supergroup or channel (negative); `block` bool: `false` takes the block back | `blocked` or `unblocked`, also for a sender that already was |
| `leave_chat` | `chat_id` i64: a basic group or supergroup | `left` |

| refusal, `ok: false` | from | |
|---|---|---|
| `code`: `not_found` | all three | TDLib does not know the chat (`getChat`: 400 "Chat not found") or the sender (400 "Unknown user identifier specified", "Unknown chat identifier specified"); nothing changed |
| `code`: `not_a_member` | `leave_chat` | the account has left the group already or was removed (its status `left` or `banned`); nothing changed |
| `code`: `not_a_group` | `leave_chat` | a one-to-one chat, a secret chat or a channel; nothing changed |
| `code`: `refused` | all three | TDLib or Telegram refused, its error beside it as `tdlib`, `{"code": <i32>, "message": <string>}`, verbatim; nothing changed |
| no `code` | all three | anything else, in its own words: the chat could not be read, or Telegram did not answer a report or a leave within 20 s (`tg serve` holds its client lock meanwhile; give a request 30 s) |

Read from TDLib's source at `11e254af` (1.8.61; `td/telegram/…`), not measured: no test and no
agent reports, blocks or leaves a real chat.

- **A report is spam from the chat's bar, and nothing else.** 1.8.61's `reportChat` takes no
  reason. With no option, no message ids and no text, on a chat whose bar offers "Report spam"
  (`chatActionBarReportSpam`, or `chatActionBarReportAddBlock` on a first contact), it reports
  the chat as spam (`messages.reportSpam`; `DialogManager::report_dialog`,
  `MessagesManager::report_dialog_from_action_bar`). Anything else goes to Telegram's report menu,
  whose entries only their labels, in the account's language, tell apart, so `message_ids` is no
  arg and a chat without the bar is `not_reportable`, read from `getChat`'s `action_bar` first:
  for a basic group whose bar TDLib knows, `reportChat` would answer ok and report nothing. A bar
  gone between that read and the report lands on the menu, and answers `not_reportable` too.
- **Report before block.** TDLib hides the bar as it reports, and blocking a user hides it as
  well (`MessagesManager::set_dialog_is_blocked`): a report after the block, or a repeat of one, is
  `not_reportable`. A report Telegram has not answered in 20 s is kept in TDLib's binlog and asked
  again until it answers.
- **`blocked` is TDLib's word, not yet Telegram's.** `setMessageSenderBlockList` (`blockListMain`,
  or none to unblock) answers from TDLib's own state and asks Telegram afterwards, from its binlog
  until Telegram answers (`set_message_sender_block_list`,
  `DialogManager::toggle_dialog_is_blocked_on_server`). Only users, supergroups and channels can be
  blocked: a basic group is `refused` ("Basic group chats can't be blocked").
- **The membership is read first.** `leaveChat` answers ok and does nothing for a group the account
  has left (`DialogParticipantManager::delete_chat_participant`'s `is_left`;
  `set_channel_participant_status_impl` for an unchanged status), so `leave_chat` reads the status
  from `getBasicGroup` or `getSupergroup` first, and a repeat whose first answer was lost is
  `not_a_member`. A supergroup's owner who leaves keeps the ownership (TDLib sets
  `chatMemberStatusCreator` with `is_member: false`). A basic group upgraded to a supergroup that
  still shows the account as a member is `refused` ("Chat is deactivated").
- **Closed, and on the full socket only**, like `delete_chat`. A client can learn whether a daemon
  knows them without acting: `"args": {}` is answered ``invalid args: missing field …`` by 0.23.0
  and later, and `unknown command: …` before. The CLI is `tg report-chat --chat <id>`,
  `tg block --sender <id> [--unblock]` and `tg leave-chat --chat <id>`.

**Serve request strictness:** `SendRequest`, its nested `media::SendFile`, `ReactRequest`,
`DeleteChatRequest`, `ReportChatRequest`, `BlockRequest` and `LeaveChatRequest` — the requests that
change a chat — are the only serve request structs carrying `#[serde(deny_unknown_fields)]`. The others are deliberately open: `WhoamiRequest{}` backs
the container's `HealthCmd` (`tg whoami`, `HealthStartupTimeout=2m`), so tightening it risks
the health gate for no benefit, and the remaining structs have caller sets that were never
audited. `dispatch_other_commands_still_ignore_unknown_args` pins the decision so a later
blanket change has to be deliberate.
