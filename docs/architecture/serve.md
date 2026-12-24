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
  TDLib's close. Measured locally with one subscriber: `tg serve` stops in 2.1 s. An upload in
  flight adds up to 3 s (**Uploads**, below).
- **A start that fails closes TDLib too.** What can fail once TDLib was asked to start is in
  `start_and_bind`, and `serve_until` shuts the client down on any error of it: a process that exits
  with its client open may crash in TDLib's teardown ([build-and-test.md](../build-and-test.md)).
- **The peer's close is read, not written.** A subscription reads (and discards) the peer's
  input to see EOF, so a half-close ends it: `serve_client::stream` keeps its write half alive
  for exactly that reason. A peer that vanishes without a close is found by the heartbeat write.
- **The channel is lossy by design.** `UPDATE_CHANNEL_CAPACITY` (1024) bounds how far a
  subscriber may fall behind; past it tokio drops updates for that receiver alone, the sender
  never blocks, and the subscriber gets `lagged`. The short-lived receivers (auth, a text's
  confirmation) share the same channel and gain from the larger capacity; a send with files has a
  queue of its own (`SendOutcomes`, [sending.md](sending.md)).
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

**Uploads (a `send` with `files`, since 0.28.0):** a file of 2 GB may upload for more than an hour,
and nothing else waits for it. How the wait itself works is in [sending.md](sending.md).

- **The client lock is held for the hand-over alone.** `serve::dispatch` answers a request, or
  returns `Dispatched::Uploading` once TDLib has the files; `handle_connection` lets go of the lock
  and then waits for the response. Pinned by
  `other_requests_are_answered_while_uploads_are_waited_for`. The connection itself answers in
  order, so its next request waits.
- **A stop answers every upload**, since a caller that loses its connection has no record of what
  was queued and would send all of it again. From the shutdown switch on, an upload has
  `UPLOAD_GRACE_SECS` (3) for its confirmation, inside the drain's 5 s, and is then answered as
  `unconfirmed`; one handed over after the switch is answered so at once.

**Users' profiles (`user_profile` and `user`, since 0.24.0):** for Mycelium, which keeps each
Telegram account's usernames, phone number and own name, fresh by events rather than by asking
again on a clock. One shape, `user_profile::UserProfile`, for the event and the lookup, written by
`UserProfile::from_user` alone; its keys are in the README → *One user*. Read from `td_api.tl` (as
tdlib-rs 1.4.0 pins it) and TDLib's source at `11e254af` (1.8.61, `td/telegram/UserManager.cpp`),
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

**Its own faults (`TG_FAULTS_URL`, since 0.26.0):** what fails inside `tg serve` with nobody asking
was a line on stderr alone. With the variable set it is also a JSON document sent to that address,
in the fault protocol's version 1 (Medic's), so that it becomes a bug by itself. The document and the
answer are in the README; `src/faults.rs` is all of it. What the code relies on:

- **A `Fault` is what ended something, and `Fault` lists them all.** Its site is a literal and it is
  made at one place, which a test holds; its kind is tg's own type or a number.

| site | kind | when |
|---|---|---|
| `reaction-poll.stop` | `Dropped`, `Unverified` | the poll stopped on its own guard, until a restart |
| `reaction-poll.close` | the error's | the poll ended with a chat TDLib would not close; once, however many |
| `reaction-poll.panic`, `connection.panic`, `serve.panic` | `Panic` | a panic in the poll, in a connection, or anywhere else (TDLib's receive loop is a thread of its own) |
| `socket.prepare`, `socket.bind`, `socket.accept` | the error's | a socket that could not be made ready, bound or accepted on |
| `tdlib.start` | the error's | TDLib did not reach a signed-in session |
| `tdlib.sync` | `TimedOut` | TDLib had reached Telegram and did not finish its sync within the wait |
| `tdlib.files` | the error's | TDLib did not take the limit on the files it keeps (`TG_FILES_MAX_MIB`); it serves on |
| `tdlib.close` | `LoggedOut`, `Closed` | TDLib closed while `tg serve` was running; every request fails from then on |
| `tdlib.reclaim` | `StillHeld` | a task still held the client at shutdown, so TDLib was not closed |

- **An error's kind is its type and number** (`Cause`): a `TgError`'s variant, `TdLib.<code>`, or
  `Io.<ErrorKind>` with the system's number in the words. Never its text, which holds names and ids.
- **Expected, and so not reported:** a client that went away, also before it was accepted; Telegram's
  "Too Many Requests"; no network, and a sync that timed out before TDLib had reached Telegram; a chat
  that is gone when it is to be closed; the shutdown, whose switch ends the watch for TDLib's
  `authorizationStateClosed` before `tg serve` closes TDLib itself. A failed poll of one chat is
  neither: the round goes on. An error answered over the socket is the caller's.
- **Panics come from the process's panic hook**, as they happen: a task's `JoinHandle` tells only who
  joins it, which is at shutdown. The task is known by a task-local (`in_task`). The report holds the
  module and line when the panic is in tg's own code, and never its message, which stays on stderr.
- **Nobody waits.** `report` counts, writes one small file and returns; one task sends. The first of a
  site and kind goes at once, repeats within ten minutes add to its count, and what is kept goes with
  the next report or start: no timer, no retry. However fast something fails (an accept that fails in
  a loop), it is one file and one request a window.
- **What is not taken is kept** in `faults/` in the data directory, a file per site and kind, at most
  50. `202` with `filed` or `invalid` lets go of a document; no answer within 5 s, or any other one,
  does not. A send that fails is a line on stderr and never a fault: the sending task's own panic is
  not reported. At its end `tg serve` gives a report still on its way at most 2 s.
- **The address is used as given**: no redirect, no proxy, and it is never printed.
- **Off is nothing at all**: no hook, no task, no folder. A value that is no http address is off too,
  with a line: Telegram does not go down over it.
- **Tests** send to a stand-in that holds each document to the protocol's rules (`faults::stand_in`),
  and those rules agree with the protocol's own cases where `MEDIC_HOME` says they are checked out.
  Never provoke a fault on a running server: it would be reported.

**What TDLib keeps of its files (`TG_FILES_MAX_MIB`, since 0.27.0):** `download` hands the caller a
copy, and TDLib keeps its own under `files/`, which nothing removed: on the server 8.6 GiB by
2026-12, all but four small files of it byte for byte in Mycelium too. `src/files_limit.rs` turns
on TDLib's own storage optimizer. What it relies on, read from TDLib's source at `11e254af` (its
header names the files):

- **Once a day, by size alone.** The first run is 1 to 17 minutes after the option is set
  (`GC_DELAY`, `GC_RAND_DELAY`), the next a day after the last. `storage_max_files_size` is in KiB. The age limit, 23 hours by TDLib's
  default, is set out of reach, so a file goes only when the rest do not fit.
- **What it never removes:** a file written within the last hour (`storage_immunity_delay`), so a
  download is not taken from under its caller, and stickers, profile photos, thumbnails and
  wallpapers.
- **The options stay in TDLib's database**, so `tg serve` says "off" too when the variable is unset;
  left unsaid, an earlier limit would stay on.
- **A refusal is a fault, not an end**: Telegram does not go down over a cache.

**Serve request strictness:** `SendRequest`, its nested `media::SendFile`, `ReactRequest`,
`DeleteChatRequest`, `ReportChatRequest`, `BlockRequest` and `LeaveChatRequest` — the requests that
change a chat — are the only serve request structs carrying `#[serde(deny_unknown_fields)]`. The others are deliberately open: `WhoamiRequest{}` backs
the container's `HealthCmd` (`tg whoami`, `HealthStartupTimeout=2m`), so tightening it risks
the health gate for no benefit, and the remaining structs have caller sets that were never
audited. `dispatch_other_commands_still_ignore_unknown_args` pins the decision so a later
blanket change has to be deliberate.
