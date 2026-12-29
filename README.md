# tg

A modern CLI tool for interacting with Telegram, built in Rust using [TDLib](https://core.telegram.org/tdlib).

## Features

- **Authentication** — interactive login with phone number, verification code, and optional 2FA
- **Bot support** — authenticate bots and send messages as a bot via the Telegram Bot HTTP API
- **Chats & Groups** — list direct message chats, group chats, or unread conversations
- **Messages** — read message history with date filtering (`--since-utc`)
- **Send** — send messages to contacts or groups by name, @username, or chat ID
- **Search** — find contacts by name
- **Download** — download media attachments from messages
- **Reactions** — every listed message carries its emoji reactions; `tg react` adds one or takes it back, and `tg message` reads one message again
- **Mark read/unread** — manage read state of chats
- **Delete a chat** — `tg delete-chat` deletes a one-to-one chat for yourself, unless it holds a message later than the one you saw
- **Report, block, leave** — `tg report-chat` reports a chat as spam from its "Report spam" bar, `tg block` blocks a sender (or `--unblock`s it), `tg leave-chat` leaves a group
- **Long-lived server** — `tg serve` keeps a TDLib client warm so every other `tg <cmd>` skips cold start
- **Live events** — `tg stream` prints new, edited and deleted messages, and users' profile changes, from `tg serve` as they happen (machine use)
- **Users** — `tg user <id>` looks up one user's name, usernames and, where Telegram shares it, phone number
- **Bulk sync** — fetch new messages for multiple chats in a single session (machine use)
- **JSON output** — pass `--json` to any command for machine-readable output

## Requirements

- Rust 2024 edition (1.85+)
- A Telegram account
- API credentials from [my.telegram.org](https://my.telegram.org)

TDLib is downloaded automatically during build via the `tdlib-rs` crate's `download-tdlib` feature.

## Building

```bash
cargo build                # Debug build
cargo build --release      # Release build

make release               # Release build + copy TDLib library
make install               # Install symlink to ~/bin (BIN_DIR=... to override)
```

## Authentication

Run `tg auth` to start an interactive login:

```bash
tg auth
```

You will be prompted for:

1. **API ID** and **API hash** (from [my.telegram.org](https://my.telegram.org))
2. **Phone number** (E.164 format, e.g. `+1234567890`)
3. **Verification code** sent to your Telegram app
4. **2FA password** (if enabled)

Credentials and session data are stored in your OS data directory (`~/Library/Application Support/tg` on macOS, `~/.local/share/tg` on Linux). Subsequent commands use the saved session automatically.

You can also provide credentials via environment variables:

```bash
export TG_API_ID=123456
export TG_API_HASH=0123456789abcdef0123456789abcdef
export TG_PHONE=+1234567890
tg auth
```

### Bot authentication

Authenticate a bot using its token from [@BotFather](https://t.me/BotFather):

```bash
tg auth bot
tg auth bot --token 123456:ABC-DEF1234ghIkl-zyx57W2v1u123ew11
```

The token can also be set via `TG_BOT_TOKEN`. Bot credentials (username, ID, token) are stored alongside your user credentials.

## Usage

```bash
# List chats
tg chats [--limit 50 | --all] [--json]
tg groups [--limit 50 | --all]
tg unread

# Read messages
tg messages "John Doe" [--limit 20] [--since-utc 2026-03-01]
tg messages --chat -1001666847309 [--limit 20]

# Send messages
tg send "John Doe" -m "Hello!"
tg send --id 123456789 -m "Hello!"
tg send --to @username -m "Hello!"
tg send --group "Family" -m "Hi all!"

# Formatted messages (see "Message formatting" below)
tg send --to @username --parse-mode HTML -m "<b>bold</b> and <code>code</code>"
printf '<b>bold</b>\n<i>italic</i>' | tg send --to @username --parse-mode HTML

# Send as a bot
tg send --as @mybot --to @someone -m "Hello from bot!"
tg send --as @mybot --to 123456789 -m "Hello!"
tg send --as @mybot --to @someone --parse-mode HTML -m "<b>Hello</b>"

# Read one message again, wherever it lies in the chat, reactions included
tg message --chat -1001666847309 --message 89508544512 [--json]

# React to a message, or take the reaction back
tg react --chat -1001666847309 --message 89508544512 👍
tg react --chat -1001666847309 --message 89508544512 👍 --remove
tg react --chat -1001666847309 --message 89508544512 --remove    # whatever reaction you have there

# Download media
tg download --chat -1001666847309 --message 42 [--output-dir .] [--priority 16]

# Search contacts
tg search "John"

# Look up one user by id: name, usernames and, where Telegram shares it, phone number
tg user 123456789 [--json]

# Manage read state
tg mark-read "John Doe"
tg mark-unread --id 123456789

# Delete a one-to-one chat for yourself, unless it holds a message later than --through (Unix seconds)
tg delete-chat --id 123456789 --through 1790000000

# Report a chat as spam from its "Report spam" bar, block its sender, leave a group
tg report-chat --chat 123456789
tg block --sender 123456789 [--unblock]
tg leave-chat --chat -1001666847309

# Run the long-lived server so other commands skip cold start
tg serve

# Follow message events and users' profile changes from the running server, one JSON line each
tg stream
```

### Message formatting

`--parse-mode` (socket arg `parse_mode`) accepts exactly `HTML` and `MarkdownV2`,
case-sensitive. Absent means plain text — byte-for-byte the behaviour `tg` has always had.
An explicit JSON `null` on the socket means the same as absent, because that is what an
unset optional serialises to in Go, in Python and in `tg`'s own CLI proxy. Any other value,
including `html` or an empty string, is refused with

```
invalid parse_mode '<value>'. Expected `HTML` or `MarkdownV2`
```

and **nothing is sent** — `tg` never quietly downgrades a formatted body to plain text.

TDLib parses the markup **locally** (`parseTextEntities` is a static request: no Telegram
round trip, nothing to rate-limit or retry), so malformed markup comes back as TDLib's own
error text and nothing is sent then either. Errors are prefixed `parse_mode <MODE>: ` so a
caller can tell a permanent markup fault from a transient send failure; retrying the same
body will fail identically. Only some errors name a byte offset — the unsupported-tag and
unterminated-entity classes do, the "character is reserved" class does not — so do not build
a repair loop that depends on finding one.

**Use `HTML`.** It is the safer of the two by a wide margin, and it is the recommended default.

`HTML` is not general HTML — it is Telegram's tiny tag whitelist:

`b`/`strong`, `i`/`em`, `u`/`ins`, `s`/`strike`/`del`, `a href`, `code`,
`pre` (and `pre` + `code class="language-rust"`), `blockquote` (optionally `expandable`),
`tg-spoiler`, `tg-emoji`.

There are no headings, lists, `hr`, `p` or `br` tags: `<h1>`, `<p>`, `<br>` and `<span>` are
errors, not ignored markup. Use `\n` for line breaks. Tag names are case-insensitive
(`<B>` works).

**Escape `&`, `<` and `>` as `&amp;`, `&lt;`, `&gt;` on every body before setting
`parse_mode=HTML` — all three, unconditionally.** Escaping selectively is the trap: a bare
`<` in prose (`a < b`) is a loud error, but two other paths are silent, and both are shapes
an agent writes often:

- **A matched pair of whitelisted tags anywhere in the body becomes formatting.**
  `wrap it in <b>...</b> tags` is delivered as `wrap it in ... tags` with "..." bolded, and
  `the <code>--parse-mode</code> flag` loses its tags the same way. `ok:true`, no error.
- **Entity decoding runs exactly once**, so text that was already escaped upstream is
  un-escaped: `type &lt;b&gt;` arrives as `type <b>`, and `&amp;amp;` arrives as `&amp;`.

Which entities decode is narrower than it looks, and is *not* a reason to skip escaping `&`:
only four **named** entities decode (`lt`, `gt`, `amp`, `quot`), so `&nbsp;`, `&apos;` and
`&copy;` stay literal — but **every numeric character reference decodes**, decimal and hex
alike (`&#8364;` → `€`, `&#x41;` → `A`, `&#x1F600;` → 😀). An unmatched surrogate escape such
as `&#xD800;` is a hard error, so a body merely *discussing* one fails the send. A bare `&`
not followed by an entity (`AT&T`) does pass through unchanged.

**`MarkdownV2` is dangerous for text that was not written as MarkdownV2**, which is why it
is not the recommendation. It reserves eighteen characters —
``_ * [ ] ( ) ~ ` > # + - = | { } . !`` — plus the backslash, which the character list
conventionally omits because it is the escape character itself. Two failure modes:

- **Loud:** a reserved character on its own hard-errors — including the pairable ones, whose
  error is about the unterminated entity rather than the character:
  `hello. world!` → ``Character '.' is reserved and must be escaped``,
  `5 * 3 = 15` → `'=' is reserved`, `cost is $5 (approx)` → `'(' is reserved`,
  `a | b` → `'|' is reserved`, `x_y` → ``Can't find end of Italic entity``.
- **Silent:** the pairable ones **corrupt the message with no error at all** when the body
  happens to contain a matching pair — `` _ `` (italic), `*` (bold), `~` (strikethrough),
  `` ` `` (code), `__` (underline), `||` (spoiler) and `[…]` (deleted outright without a
  following `(url)`, a link with one). So does a `>` at the **start of a line** (blockquote —
  the one reserved character that is silent even alone; mid-line it errors), and a backslash
  anywhere, which is eaten always, even singly.

  ```
  in:  path /usr/local/bin/x_y_z      out: path /usr/local/bin/xyz   ← "y" italicised
  in:  see [attachment] for details   out: see attachment for details
  in:  backup is at C:\Data\2026      out: backup is at C:Data2026
  in:  > he said the deal is off      out: " he said the deal is off" ← blockquote
  ```

  All four are `ok:true` with characters deleted. Paths, `snake_case` identifiers, Windows
  paths, bracketed asides and quoted lines are the most common shapes in an agent-written
  message, so this is not a corner case. Under `MarkdownV2` the **caller** carries 100% of
  the escaping burden: `tg` passes the body to TDLib verbatim and computes no offsets and
  escapes nothing on the caller's behalf.

## Machine use

`tg serve` runs a long-lived background process that keeps one TDLib client warm and exposes it over a Unix socket. Every other `tg <cmd>` automatically routes through it when it's up — and falls back to in-process TDLib (today's behaviour) when it isn't. Nothing breaks without the server; what only it does is ring `subscribe`'s live events and poll group reactions (see *Reactions*).

### Running the server

```bash
tg serve                                  # foreground
podman exec -d tg tg serve                # backgrounded inside a container
```

The socket path is resolved in this order:

1. `TG_SERVE_SOCKET=/explicit/path` — use that path verbatim.
2. `TG_SERVE_SOCKET=` (set but empty) — disabled; clients always use in-process TDLib.
3. `$XDG_RUNTIME_DIR/tg.sock` if `XDG_RUNTIME_DIR` is set.
4. `$DATA_DIR/tg/serve.sock` (e.g. `~/Library/Application Support/tg/serve.sock` on macOS).

`TG_REACTION_POLL=off` turns off the server's poll of group reactions (see *Reactions*).

`TG_SERVE_READ_SOCKET=/path` (since 0.21.0) binds a second socket beside the first, also `0600`,
that serves only the reads: `whoami`, `chats`, `groups`, `unread`, `search`, `messages`,
`message`, `user`, `download`, `sync` and `subscribe`. Every other `cmd` (`send`, `react`, `mark_read`,
`mark_unread`, `delete_chat`, `report_chat`, `block`, `leave_chat`, and any added later) is answered there with `ok: false` and does
nothing. A reader that must never write to a chat is given only this one, in a directory of its
own, so it cannot reach the full socket: Mycelium on the server. Unset or empty, there is none; the
same path as the full socket refuses to start.

`TG_FILES_MAX_MIB=1024` (since 0.27.0) bounds what TDLib keeps of the files it downloads (`files/` in
the data directory), in MiB: once a day it removes the ones used longest ago until the rest fit. A
file removed is downloaded again when it is next asked for; one TDLib got within the hour is never
removed. Unset or empty, which is the default, TDLib keeps every file; anything but a whole number
above zero refuses to start.

`TG_FAULTS_URL=http://…` (since 0.26.0) sends the server's own failures there: each one that nobody
asked for (the reaction poll stopping, a panic, a socket that cannot be bound, TDLib not starting or
closing by itself) as a JSON document in a `POST`, with no message, name, phone number, chat id or path in it.
Unset or empty, which is the default, nothing is sent or kept; no other command reads it.

```json
{"faults": [{"v": 1, "id": "3f2b8c1e-5d4a-4e6f-9a7b-1c2d3e4f5a6b", "app": "tg", "repo": "tg",
  "site": "reaction-poll.stop", "kind": "Unverified", "count": 1,
  "first": "2026-12-22T14:03:07.120Z", "last": "2026-12-22T14:03:07.120Z",
  "build": "0.26.0", "platform": "Linux", "detail": "The reaction poll stopped: …"}]}
```

The receiver answers `202` with `{"results": ["filed"]}`, one result per document, in order: `filed`,
or `invalid: <field>: <why>`. Anything else, and tg keeps them (at most 50 kinds, in `faults/` in its
data directory) for its next report or start.

The socket is created with `0600` permissions. Concurrent connections are accepted, but TDLib calls are serialised internally — slow commands (e.g. `download`) block the channel until they complete. The upload of a `send` with files does not (since 0.28.0): it holds up its own connection alone, and other connections are answered meanwhile, other sends included.

**Operational notes:**

- `tg auth`, `tg auth bot`, and `tg auth status` cannot run while `tg serve` is active. Stop the server first, run auth, then start the server again.
- Bot sends (`tg send --as <bot>`) use the HTTP API and bypass the socket — they work whether the server is up or not.
- Restarting the server gives you a cold TDLib but the on-disk session survives, so re-auth is not needed.

### Wire protocol (for non-`tg`-CLI clients)

Newline-delimited JSON on the Unix socket. One request per line, one response per line, in arrival order.

Request: `{"id": "<opaque>", "cmd": "<command>", "args": { ... }}`
Response (success): `{"id": "<echoed>", "ok": true, "result": <value>}`
Response (failure): `{"id": "<echoed>", "ok": false, "error": "<message>"}`

One failure carries both: a media `send` that delivered some elements and then
could not finish answers `ok: false` with the error **and** a `result` holding the
per-element record — see [`send` with attachments](#send-with-attachments). `ok`
keeps its meaning (the request did not do what was asked), so a caller that reads
only `ok` is never told a failure succeeded; what it gains is being able to learn
which elements arrived instead of assuming none did. Every other failure has no
`result`.

A refusal whose caller acts on why carries the reason as one word, `code`, beside
`error` (since 0.17.0): `{"id": "1", "ok": false, "code": "newer_messages", "error": "…"}`.
Only [`delete_chat`](#delete_chat-since-0170) and [`report_chat`, `block` and
`leave_chat`](#report_chat-block-and-leave_chat-since-0230) refuse so; their `refused` carries
TDLib's own error beside it, `"tdlib": {"code": 400, "message": "…"}` (since 0.23.0). Every other
failure has no `code`.

`cmd` is one of: `whoami`, `chats`, `groups`, `unread`, `search`, `messages`, `message`, `user`, `send`, `react`, `download`, `mark_read`, `mark_unread`, `delete_chat`, `report_chat`, `block`, `leave_chat`, `sync`, `subscribe`. `args` field names are snake_case and match the corresponding CLI flags. The `result` shape matches each command's `--json` output today. `subscribe` is different: it turns the connection into an event stream — see [Live events](#live-events-subscribe-and-tg-stream-since-0110).

`send` rejects unknown `args` keys rather than ignoring them:

```json
{"id": "1", "ok": false, "error": "invalid args: unknown field `x`, expected one of `message`, `name`, `id`, `to`, `group`, `parse_mode`, `files`, `reply_to`"}
```

So do [`react`](#react-since-0120), [`delete_chat`](#delete_chat-since-0170), `report_chat`, `block` and `leave_chat`. The other commands still ignore unknown keys. For a
recipient or identity field, a silent drop means a message delivered to the wrong place with
`ok: true`, which is worse than a refusal the caller can retry.

#### `send` with attachments

`args.files` sends 1-10 local files as **one** Telegram message, with `args.message` as the
caption (an empty `message` sends none). A voice note is always the one file
([below](#a-voice-note-since-0180)). Omit the key entirely (or pass `null`) for a text-only send — that path is byte-identical
to the pre-`files` contract, so a caller that never attaches anything needs no change.

```json
{"id": "1", "cmd": "send", "args": {
  "to": "@someone",
  "message": "The terrace at noon",
  "parse_mode": "HTML",
  "files": [
    {"path": "/outbox/42/0/terrace.jpg", "kind": "photo", "width": 1024, "height": 768},
    {"path": "/outbox/42/1/terrace.mp4", "kind": "video"}
  ]
}}
```

Per entry:

| field | meaning |
|---|---|
| `path` | **required**, absolute, must exist and be readable *by the daemon* |
| `kind` | `"photo"`, `"video"` or `"audio"` (since 0.29.0), `"file"` or `"voice"` (since 0.18.0); absent means `"file"` |
| `width`/`height` | pixel dimensions of a `"photo"` or a `"video"`; `0` or absent says they are not known. Read for no other kind |
| `duration` | length in whole seconds: a voice note's, 1 or more, required for `"voice"`; a `"video"`'s or an `"audio"` file's, where `0` or absent says it is not known. Refused for any other kind |
| `waveform` | a voice note's waveform: exactly 64 integers, each 0-100, oldest first. Required for `"voice"`, refused for any other kind |

`files[]` is as closed as `send` itself — an unknown key is refused:

```json
{"id": "1", "ok": false, "error": "invalid args: unknown field `mime`, expected one of `path`, `kind`, `width`, `height`, `duration`, `waveform`"}
```

**The recipient sees the path's basename.** No TDLib input type carries a filename or a MIME
type, so the *only* way to control the delivered name is the name on disk; `tg` renames nothing.
Materialise each file under the name it should arrive as (a per-file directory is the simplest way
to keep two files with the same basename apart, as in the example above).

Refused in-band, with nothing sent, before any Telegram lookup:

- `files` present but empty (omit the key instead)
- more than 10 entries (`a Telegram album carries at most 10`)
- an unknown `kind`
- kinds mixed in one request (`mixes kind`), but for photos beside videos, which go as one album
  (since 0.30.0): the files of one message are otherwise all of one kind, so there is no single
  message to send; split it into two
- a relative path, a missing file, a directory, or a file the daemon cannot open
- a file over 2,097,152,000 bytes, the most Telegram takes from an account without Premium (since
  0.28.0)
- a `width`/`height` on a `"file"` entry, any on an `"audio"` one (even `0`), or a negative dimension
- a negative `duration` on a `"video"` or an `"audio"` entry, or a `waveform` on one
- a `"voice"` entry beside any other file, or any `width`/`height` on one (even `0`)
- a `"voice"` entry without `duration` or `waveform`, a `duration` under 1, a `waveform` of other
  than 64 levels or with a level outside 0-100 (named by its index); a `duration` or `waveform`
  on a `"photo"` or a `"file"`

A `"photo"` over 10 MiB (10,485,760 bytes) and an empty file are refused with nothing sent too, by
TDLib and in its words, once the chat is found.

**Confirmation differs from a text send, deliberately.** A local file is uploaded *after* the send
call returns, so `send` with `files` waits for Telegram to confirm every element and answers
`ok: false` if it does not — it never returns a temporary message id as a success. A text
send's 10s behaviour is unchanged (it still answers `ok: true` with the local id on timeout). On
success, `result.message_id` is the real id of the first element, the one carrying the caption.

**It waits by size (since 0.28.0): 300 s, plus 1 s for every 500,000 bytes, begun ones included, of
all the request's files together**, from the moment TDLib has taken them. 1 GB is 2,300 s, the largest
file 4,495 s. A caller's own deadline is that plus a margin for what comes before it: the
wait for a slow request on another connection, finding the recipient, checking `reply_to` (10 s at
most). A caller that gives up first learns nothing of the outcome. The next request on the *same*
connection is read once the upload is answered, so send what should not wait on another one.
Texts, that is: have **one** request with files under way at a time. Telegram takes the uploads of
two in the order they were handed over, whatever their chats, so a small file sent beside a large
one waits behind it while its own time runs, and can end `unconfirmed` though it arrives later.

##### Per-element outcomes (since 0.6.0)

**An album is N independent Telegram messages**, each confirmed separately, so "the send failed"
is not a fact about the message: elements Telegram already confirmed are in the recipient's chat
and nothing takes them back. A media `send` therefore reports what happened **per element**, on
success and on failure alike, under `result.elements`:

| list | meaning | what to do |
|---|---|---|
| `delivered` | `[{"index": N, "message_id": M}]`, ascending by index — Telegram confirmed these | record them; **never resend** |
| `failed` | `[{"index": N, "error": "..."}]` — Telegram reported these as failed | nothing was delivered, so these and only these are safe to resend |
| `unconfirmed` | `[N, ...]` — bare indices whose outcome had not arrived when the wait ended | TDLib may still be uploading; **do not resend blindly**, check the chat |

`index` is the element's position in the request's `files` array. The three lists are disjoint and
together cover every element of the request, so "not in `delivered`" is a complete answer to what
still has to be sent. An empty list is omitted rather than sent as `[]`.

Full success — every element confirmed:

```json
{"id": "1", "ok": true, "result": {
  "message_id": 900,
  "chat_id": 42,
  "elements": {"delivered": [{"index": 0, "message_id": 900}, {"index": 1, "message_id": 901}]}
}}
```

Partial delivery — `ok: false`, with the record of what arrived:

```json
{"id": "1", "ok": false,
 "error": "send: 1 of 2 file(s) were not delivered; ALREADY DELIVERED, do not resend: files[0] ('a.jpg') as message 900; not delivered, safe to resend: files[1] ('b.jpg'): PHOTO_INVALID_DIMENSIONS",
 "result": {
   "chat_id": 42,
   "elements": {
     "delivered": [{"index": 0, "message_id": 900}],
     "failed": [{"index": 1, "error": "PHOTO_INVALID_DIMENSIONS"}]
   }
 }}
```

The failure `result` has **no `message_id`**: there is no single id for a send that did not
complete, and inventing one would report a delivery Telegram never confirmed. Read
`result.elements`.

A wait that ends before Telegram has answered for every element produces the same shape with
`unconfirmed` in place of `failed` — the elements Telegram confirmed are still reported, and the rest
are still uploading rather than known-lost. It ends when its time runs out (`after 304s`, here for
2 MB), when `tg serve` is stopped (`when tg was stopped`, 3 s after the signal at the latest, since
0.28.0) or when TDLib closes (`when TDLib closed`):

```json
{"id": "1", "ok": false,
 "error": "send: 1 of 2 file(s) were still uploading after 304s; ALREADY DELIVERED, do not resend: files[0] ('a.jpg') as message 900; still unconfirmed and may yet be delivered — check the chat before resending: files[1] ('b.jpg')",
 "result": {
   "chat_id": 42,
   "elements": {"delivered": [{"index": 0, "message_id": 900}], "unconfirmed": [1]}
 }}
```

**What a caller must branch on:** `ok` first (the request did not do what was asked), then
`result.elements.delivered` for the indices already in the chat — present on a failure too. A
retry sends a fresh `send` with only the elements left over; a one-element `files` array is an
ordinary single-file send, so resending one remaining file needs nothing special.

A failure carries no `result` at all when nothing reached Telegram — a refused request (every
bullet above), an unknown recipient, or a `sendMessageAlbum` that errored outright. In that case
nothing was delivered and nothing is queued.

A text send's result is unchanged and carries no `elements` key, so its presence also tells a
caller "this was a media send".

A daemon that predates attachments refuses the key loudly — "unknown field \`files\`" — and
delivers nothing, so no capability probe is needed.

##### A video or an audio file (since 0.29.0)

`"kind": "video"` sends the file as a Telegram **video** (`inputMessageVideo`), played in the chat,
and `"kind": "audio"` as an **audio track** (`inputMessageAudio`), in place of a document to
download. 1-10 of one kind go as one album, the caption on the first, and so do videos and photos
together (since 0.30.0; an older daemon refuses those, having sent nothing: `mixes kind`):

```json
{"id": "1", "cmd": "send", "args": {
  "id": 5550001,
  "message": "The terrace at noon",
  "files": [{"path": "/outbox/42/0/terrace.mp4", "kind": "video", "duration": 14, "width": 1280, "height": 720}]
}}
```

- **The kind is the caller's to decide, and the encoding its to know**: `tg` never looks into the
  file. Telegram plays an MP4 (H.264) as a video, an MP3 or an M4A as an audio track; send any other
  type as `"file"`.
- **A measure the caller does not know is left out**, and goes to Telegram as `0`: `tg` has nothing
  to read it from the file with. Whether a bubble then shows a length before it is played is
  Telegram's and the reading app's, and not measured.
- An audio file goes without a title or a performer: the app that shows it falls back to its filename.
- A message listing reads it back as `content_type: "video"` or `"audio"`
  ([the texts](#a-messages-text-and-its-caption)).
- A daemon older than 0.29.0 refuses it loudly, having sent nothing: `kind 'video' is not supported`.

##### A voice note (since 0.18.0)

`"kind": "voice"` sends the file as a Telegram **voice note** (`inputMessageVoiceNote`): a play
button with the caller's length and waveform, not a document. It is the request's only file —
Telegram puts no voice note in an album — and may carry a caption (`message`) and a `reply_to` like
any send:

```json
{"id": "1", "cmd": "send", "args": {
  "id": 5550001,
  "message": "",
  "files": [{"path": "/outbox/42/0/voice-note.ogg", "kind": "voice", "duration": 42,
             "waveform": [0, 4, 12, 30, 55, 71, 64, 40, 22, 35, 60, 88, 100, 92, 70, 48, 30, 18, 26, 44, 66, 80, 74, 58, 40, 28, 20, 14, 24, 38, 52, 63,
                          70, 76, 68, 54, 42, 33, 25, 18, 12, 20, 34, 50, 62, 71, 79, 85, 77, 60, 45, 32, 22, 15, 10, 8, 12, 18, 14, 9, 6, 3, 1, 0]}]
}}
-> {"id": "1", "ok": true, "result": {"message_id": 900, "chat_id": 5550001,
    "elements": {"delivered": [{"index": 0, "message_id": 900}]}}}
```

- **The recording is the caller's to make**: Ogg Opus, mono, as TDLib documents a voice note. `tg`
  neither probes nor transcodes it (its image has no decoder), so `duration` and `waveform` are
  taken as given and the bytes go up as they are.
- **The waveform is scaled and packed by `tg`.** Each level 0-100 is rounded to Telegram's 0-31,
  and the 64 values are packed 5 bits each into a little-endian bit stream, the first level in the
  lowest bits of the first byte — 40 bytes, the layout Telegram's apps write and read — and handed
  to TDLib in base64, as its JSON carries every `bytes` field.
- **The answer is any media send's**: confirmed by Telegram in the time its size gives it or
  `ok: false`, with `result.elements` for the one element.
- A message listing reads it back as a voice note: `content_type: "voice"`, its text `[Voice: 0:42]`
  (or `[Voice: <caption>]`), and `content` of kind `voice` with `duration_seconds` as sent.
- A daemon older than 0.18.0 refuses it loudly, having sent nothing: "unknown field
  \`duration\`" (or \`waveform\`, whichever key it meets first).

#### `send` as a reply (since 0.7.0)

`args.reply_to` sends the message — text, one file or an album — as a **native Telegram reply** to
a message already in the destination chat:

```json
{"id": "1", "cmd": "send", "args": {"message": "Thanks, fixed.", "id": -1009876543210, "reply_to": 962592768}}
-> {"id": "1", "ok": true, "result": {"message_id": 963641344, "chat_id": -1009876543210, "reply_to_message_id": 962592768}}
```

- `reply_to` is a **TDLib message id**: `server_id << 20`, exactly what `tg messages` and `tg sync`
  print as `id`. It is never the bare server id a `t.me/c/…/918` link shows; a value that is not
  a positive multiple of 2^20 is refused before the recipient is resolved (`invalid reply_to …`).
- The target must be in **the chat being sent to**. A TDLib message id only means something within
  its chat, and the same number can name an unrelated message elsewhere, so `send` proves the
  target first — `getMessage` in that chat, then `messageProperties.can_be_replied` — and refuses
  with `reply_to message … is not accessible in chat …` (or `cannot be replied to`) having sent
  nothing. The check exists because TDLib does not refuse a reply it cannot honour: it sends the
  message anyway, unthreaded. It is bounded at 10s (a target TDLib has not cached is fetched
  over the network) and refuses on expiry, again having sent nothing.
- `result.reply_to_message_id` is present only when TDLib **confirmed** it attached that reply —
  read from the message the server accepted: on a media send, from the first element's
  confirmation once its upload lands, never from the queued copy. A send that asked for a reply
  and came back without the key may have been delivered as an ordinary message.
- A client can prove a daemon carries `reply_to` without sending anything: a recipient-less
  request with `"reply_to": 1` is answered `invalid reply_to 1: …` by 0.7.0 and later, but
  `unknown field` (0.4.6-0.6.x) or the missing-recipient error (older, which drop the field).
- Absent `reply_to` is an ordinary send, byte-identical to before. The CLI has no flag for it;
  like `files`, it is a socket-protocol feature.

A daemon that predates replies refuses the key loudly — "unknown field \`reply_to\`" — and
delivers nothing.

#### `react` (since 0.12.0)

`react` puts the account's emoji reaction on one message, or takes it back:

```json
{"id": "1", "cmd": "react", "args": {"id": -1009876543210, "message_id": 962592768, "emoji": "👍"}}
-> {"id": "1", "ok": true, "result": {"chat_id": -1009876543210, "message_id": 962592768, "emoji": "👍", "chosen": true}}

{"id": "2", "cmd": "react", "args": {"id": -1009876543210, "message_id": 962592768, "emoji": "👍", "remove": true}}
-> {"id": "2", "ok": true, "result": {"chat_id": -1009876543210, "message_id": 962592768, "emoji": "👍", "chosen": false}}
```

| arg | | |
|---|---|---|
| `id` | i64, required | the chat |
| `message_id` | i64, required | the message's TDLib id in that chat: `server_id << 20`, as `tg messages` and `tg sync` print `id` |
| `emoji` | string | the emoji. Required to react; with `remove` it may be `""` or absent, which takes back whatever reaction the account has on the message |
| `remove` | bool, default `false` | take the reaction back instead of adding it |

- **Closed like `send`.** An unknown key is refused (`invalid args: unknown field …`), and nothing
  goes out.
- **The target is proved first.** `message_id` must be a positive multiple of 2^20 (`invalid
  message_id …` otherwise, before TDLib is asked anything), and the message must be in that chat
  (`react: message … is not accessible in chat …: Not Found`, the last words being TDLib's).
- **Either spelling of an emoji is taken.** Telegram's reactions carry no variation selector: its
  heart is the bare `U+2764`, a keyboard's is `U+2764 U+FE0F`, and TDLib refuses a reaction that is
  not byte for byte one Telegram offers. So `react` reads the emoji Telegram offers for that
  message (`getMessageAvailableReactions`) and sends the one that equals `emoji` once variation
  selectors are set aside. `result.emoji` is the spelling Telegram holds. An emoji Telegram offers
  there in no spelling is sent as given, so the refusal is Telegram's own.
- **Success is read back.** After Telegram answers, the message is read again: `ok: true` always
  means it shows what was asked for, `chosen: true` after reacting and `chosen: false` after
  taking back. A read-back that disagrees is `ok: false`.
- **One reaction per message** for an account without Telegram Premium: another emoji replaces the
  one the account had. Taking back a reaction that is not there changes nothing and answers
  `chosen: false`. Repeating a request is safe either way.
- **Telegram's reason is passed through**, and no error names the emoji:
  `react: Telegram refused the reaction to message 962592768 in chat -1009876543210: The reaction isn't available for the message`
  (the chat does not allow that emoji, or the string is no reaction).
- It is not sent big, and it counts among the account's recent reactions, as one picked in a
  Telegram app does. Custom-emoji and paid reactions cannot be sent.
- Telegram's answer is awaited for 10 s. Past that the request fails and says the change may still
  take effect: TDLib shows a reaction on its own copy of the message before Telegram has answered.
- **One change per message at a time (since 0.15.1).** TDLib answers a second request for a change
  its copy already shows at once, without asking Telegram, so a repeat after a silence used to be
  `ok: true` from that copy alone. Now the change Telegram has not answered stays pending in the
  process, and the next `react` for that message waits up to 10 s more for its answer before doing
  anything. Still unanswered, it fails and asks nothing:
  `react: Telegram has still not answered an earlier change to message 962592768 in chat -1009876543210, so nothing was asked again; that change may still take effect`.
  Refused, a repeat of that change fails with Telegram's refusal of it; anything else then goes
  ahead as usual, and so does every request once Telegram has answered. Only one process knows
  what it asked: a change pending in a `tg serve` that stops is lost with it (reactions are not in
  TDLib's binlog), and the next process's TDLib copy may still show it.
- A client can learn whether a daemon knows `react` without reacting to anything: `"args": {}` is
  answered ``invalid args: missing field `id` `` by 0.12.0 and later, and `unknown command: react`
  before.

The CLI is `tg react --chat <id> --message <id> <emoji> [--remove]`.

#### `delete_chat` (since 0.17.0)

`delete_chat` deletes a one-to-one chat for the account alone, as Telegram's "Delete chat" does
without "Also delete for …": every message goes from the account's side, the chat leaves every
chat list, and the other person keeps theirs. It deletes nothing when the chat holds a message
later than `through`, the date of the newest message the caller saw there:

```json
{"id": "1", "cmd": "delete_chat", "args": {"id": 555000111, "through": 1790000000}}
-> {"id": "1", "ok": true, "result": {"chat_id": 555000111, "code": "deleted"}}

{"id": "2", "cmd": "delete_chat", "args": {"id": 555000111, "through": 1789999000}}
-> {"id": "2", "ok": false, "code": "newer_messages", "error": "delete_chat: chat 555000111 has a message of 2026-09-21T14:13:20Z, later than through (2026-09-21T13:56:40Z), so nothing was deleted"}
```

| arg | | |
|---|---|---|
| `id` | i64, required | the chat: for a one-to-one chat, the other person's user id |
| `through` | i64, required | Unix seconds, as Telegram dates a message: a chat whose last message is later is not deleted |

| answer | `ok` | |
|---|---|---|
| `result.code`: `deleted` | `true` | the chat is deleted. Also the answer, without asking Telegram anything, for a chat that holds no message (its history read from the end is empty): one deleted already, so a request whose answer was lost may be repeated, or one whose sender deleted the only message it had |
| `code`: `newer_messages` | `false` | its last message is later than `through`; nothing was deleted |
| `code`: `not_found` | `false` | TDLib does not know the chat (`getChat`: 400 "Chat not found"); nothing was deleted |
| `code`: `not_private` | `false` | a basic group, a supergroup, a channel or a secret chat; nothing was deleted |
| no `code` | `false` | anything else, in its own words. Telegram refused the delete (`delete_chat: Telegram did not delete chat …: <Telegram's reason>`). Telegram did not confirm it within 20 s (`… has not confirmed it …`): TDLib has deleted the chat on its side and keeps asking Telegram, and a repeat answers `deleted`. TDLib still knows no last message of the chat after its history read found one (the delete would have no bound), or that read did not finish within 8 s: nothing was deleted. The chat could not be read. `through` lies more than 5 minutes ahead of the clock (a date in milliseconds, say): nothing was asked |

- **Closed like `send`.** An unknown key is refused (`invalid args: unknown field …`), and nothing
  is deleted; `revoke` in particular is no arg: this never deletes the other person's copy.
- **The bound is the last message TDLib knows.** `deleteChatHistory(remove_from_chat_list: true,
  revoke: false)` asks Telegram to delete up to the last message TDLib knows of, and with no
  bound at all while it knows none. So `delete_chat` reads `getChat`; when it shows no last
  message (as it does for a moment after loading a chat from its database), it reads the
  history from its end, which makes TDLib load it, and reads the chat again; and it asks for
  the delete only while TDLib shows a last message, no later than `through`. A chat whose
  history read finds no message either has nothing to delete and is answered `deleted` with no
  delete asked for. A message Telegram holds that TDLib has not received yet stays, and so does
  the chat with it. A message TDLib receives in the moment between the last read and the delete,
  one local round trip, is deleted with the rest.
- **`through` is in whole seconds**, as Telegram dates messages: a message of the same second
  as the newest one the caller saw is not later, and is deleted with it.
- **Any one-to-one chat is taken**, a bot's, Telegram's service notifications and the account's
  own Saved Messages included. The caller decides which chats to delete.
- **It answers within about 30 s.** The history read is given 8 s and Telegram's confirmation
  20 s, and `tg serve` holds its client lock meanwhile. Give a request 40 s, as for `react`.
- **What a subscriber sees** is what a chat deleted in a Telegram app shows: `messages_deleted`
  for the messages TDLib held in memory, `chat_last_message` with `message_id: null`, and from
  then on `sync` with `report_deleted` answers `{"chat_deleted": true}` for the chat.
- A client can learn whether a daemon knows `delete_chat` without deleting anything: `"args": {}`
  is answered ``invalid args: missing field `id` `` by 0.17.0 and later, and `unknown command:
  delete_chat` before.

The CLI is `tg delete-chat --id <id> --through <unix seconds>`.

#### `report_chat`, `block` and `leave_chat` (since 0.23.0)

`report_chat` (`{"chat_id": <i64>, "reason": "spam"}`) reports a chat as spam from its "Report
spam" bar, `block` (`{"sender_id": <i64>, "block": <bool>}`) blocks a sender or takes the block
back, `leave_chat` (`{"chat_id": <i64>}`) leaves a basic group or supergroup. Each answers a `code`:
`result.code` `reported`, `not_reportable` (no failure: nothing was reported, the chat shows no
bar), `blocked`, `unblocked` or `left`; refused, `not_found`, `not_a_member`, `not_a_group`, or
`refused` with TDLib's `tdlib` beside it. The request and answer JSON, every code and what TDLib
does are in [docs/architecture/serve.md](docs/architecture/serve.md) → *Report, block and leave*.

### Live events: `subscribe` and `tg stream` (since 0.11.0)

A `subscribe` request turns its connection into a stream of TDLib update events. After the usual
reply, every line is an event frame, `{"event": <name>, "data": {...}}`:

```json
{"id": "1", "cmd": "subscribe", "args": {}}
{"id": "1", "ok": true, "result": {"subscribed": true}}
{"event": "new_message", "data": {"chat_id": -1001666847309, "message_id": 89508544512}}
{"event": "chat_last_message", "data": {"chat_id": -1001666847309, "message_id": 89508544512}}
{"event": "heartbeat", "data": {}}
```

| event | data | when |
|---|---|---|
| `new_message` | `{"chat_id": i64, "message_id": i64}` | TDLib `updateNewMessage` |
| `message_edited` | `{"chat_id": i64, "message_id": i64}` | `updateMessageContent` or `updateMessageEdited` — one edit usually sends both; a poll's new votes send the first (see [A poll](#a-poll-a-venue-a-location-and-an-album-since-0250)) |
| `messages_deleted` | `{"chat_id": i64, "message_ids": [i64]}` | `updateDeleteMessages`, only when permanent and not merely a cache eviction |
| `chat_last_message` | `{"chat_id": i64, "message_id": i64 \| null}` | `updateChatLastMessage`; `null` when TDLib no longer knows the last message, and while it does not, new messages can arrive without `new_message` |
| `message_reactions` | `{"chat_id": i64, "message_id": i64}` | `updateMessageInteractionInfo` (since 0.12.0): the message's reactions may have changed |
| `user_profile` | the user's profile, as [`user`](#one-user-user-since-0240) answers it | `updateUser` (since 0.24.0): a user TDLib hands out for the first time, or one whose data changed |
| `lagged` | `{"skipped": u64}` | this subscriber fell more than 1024 updates behind and lost `skipped` of them |
| `heartbeat` | `{}` | every 30 s |

A message's event is a **doorbell, not a record**: it names a chat and a message and carries no
content. Fetch what changed with `sync`, or with [`message`](#one-message-message-since-0120) when
it lies below your cursor. A missed event costs latency, never data — after `lagged`, and after
connecting, re-sync every chat you follow.

`user_profile` is the one record: the profile itself, so a consumer needs no second read for it.
TDLib sends `updateUser` before it first hands out a user's id, so loading chats and messages rings
one for each user they bring in, and again whenever anything of the user's changes, a photo or an
emoji status too: compare with what you hold. A deleted account rings with both names `""` and no
usernames. TDLib's placeholder for a user it knows nothing of but the id (`userTypeUnknown`) rings
nothing: the user's own update follows once TDLib loads it. A `user_profile` lost to `lagged` is
lost until that user's next change; read the users you hold again with
[`user`](#one-user-user-since-0240) where you must be current.

- A subscription never waits on the server's TDLib lock, so a long `download` or `sync` does not
  delay events.
- It ends when you close the connection — a half-close too, so keep your write side open.
  Anything you send after `subscribe` is ignored.
- The heartbeat's job is to find a subscriber that vanished: its failed write ends the
  subscription.
- `tg serve` ends every subscription when it shuts down.
- The first `chats`, `groups` or `unread` request after `tg serve` starts rings one
  `chat_last_message` per chat it loads (hundreds, once per server session).
- Supergroups and channels may not ring at all: TDLib delivers their updates "only for opened
  chats", and `tg` opens none. Poll them as before.
- `message_reactions` is the only sign of a reaction: Telegram does not move a message's edit date
  for one. It rings for the message's whole interaction info, so also for a channel post's view and
  forward counters and a discussion thread's reply count: read the message and compare its
  `reactions` with the ones you hold. Which reactions ring at all is under
  [Reactions](#reactions-since-0120).

`tg stream` is the CLI for it: it subscribes and prints each event line to stdout, flushed —
never the ack. It needs a running `tg serve` and never starts its own TDLib client, because that
would be a second client on the database serve holds.

```bash
tg stream
# {"event":"chat_last_message","data":{"chat_id":123456789,"message_id":45088768}}
# {"event":"heartbeat","data":{}}
```

| exit | when |
|---|---|
| `1` | `tg serve` is not reachable, refuses `subscribe`, or closes the stream |
| `0` | stdout was closed — noticed at the next line, at the latest the heartbeat |
| `0` | stdin reached EOF |

**Keep stdin open for as long as you want events** (`tg stream < /dev/null` exits at once). Under
`podman exec -i`, stdin's EOF is the only sign that the caller has gone: podman closes the exec'd
process's stdin when its client disconnects, but conmon keeps accepting its stdout, so without
the stdin rule an orphaned `tg stream` would run forever.

A `tg serve` older than 0.11.0 answers `unknown command: subscribe`; an older `tg` has no
`stream` subcommand at all. One older than 0.24.0 rings no `user_profile`.

### One user: `user` (since 0.24.0)

`user` reads one user by id, in the shape a `user_profile` event carries, so one parser reads both:

```bash
tg user 555000111 --json
# {"id": 555000111, "first_name": "Olga", "last_name": "Marsh", "usernames": ["olga_marsh", "olga_m"], "phone_number": "15555550147"}
```

```json
{"id": "1", "cmd": "user", "args": {"user_id": 555000111}}
-> {"id": "1", "ok": true, "result": {"id": 555000111, "first_name": "Olga", "last_name": "Marsh", "usernames": ["olga_marsh", "olga_m"], "phone_number": "15555550147"}}
-> {"id": "1", "ok": false, "code": "not_found", "error": "user: Telegram's client here does not know user 555000111 (User not found)"}
```

| key | |
|---|---|
| `id` | the user's id |
| `first_name`, `last_name` | the name the user set; `last_name` is `""` when there is none, both are `""` for a deleted account |
| `usernames` | the active usernames in TDLib's order, the first the one Telegram shows; always there, `[]` when there are none |
| `phone_number` | as Telegram gives it; absent, never `""`, where Telegram does not share it with this account |

- An id TDLib does not know, or one that names no user, answers `code: not_found` and changes
  nothing; `tg user` prints the error and exits 1. Any other refusal is `code: refused` with TDLib's
  error beside it as `tdlib`.
- It is a read: on the read socket too. TDLib answers from what it holds and asks Telegram only for
  a user it knows from a message alone, for at most 10 s.
- A `tg serve` older than 0.24.0 answers `unknown command: user`.

### One message: `message` (since 0.12.0)

`message` reads one message by its chat and its id, as the same object `messages` and `sync` list:

```bash
tg message --chat -1009876543210 --message 962592768 --json
# {"id": 962592768, "chat_id": -1009876543210, "sender_id": 5550101, "sender": "Giulia Ferraro", "text": "Lunch?", ..., "reactions": [...]}
```

```json
{"id": "1", "cmd": "message", "args": {"chat": -1009876543210, "message": 962592768}}
-> {"id": "1", "ok": true, "result": {"id": 962592768, "chat_id": -1009876543210, ...}}
```

It is the read a `message_reactions` event asks for. `sync` returns what is above a cursor or
inside a reconcile window, and a reaction lands on a message far below either. `sync
--oldest-first --limit 1` with a cursor one server id lower (`id - 2^20`) comes close and is not
the same: it loads a window of a hundred messages to return one, and when the message is gone it
answers with the next one instead of saying so.

- The answer is one object, not an array. `--json` prints it; without the flag it is one line of
  text.
- A message TDLib does not hold is fetched from Telegram, for at most 10 s.
- An id that names nothing in that chat is an error (`message … is not accessible in chat …: Not
  Found`, the last words being TDLib's), exit code 1, never another message.
- A `tg serve` older than 0.12.0 answers `unknown command: message`.

### One-shot bulk sync

`tg sync` is a one-shot variant of the server's `sync` command for callers that don't want to maintain a long-lived child. It reads a JSON map of `{chat_id: last_message_id}` from stdin and outputs results keyed by chat ID. Works whether or not `tg serve` is up — when the server is running, the request goes through the socket; otherwise it cold-starts TDLib.

```bash
# Stdin: map of chat ID (string) → last seen message ID (integer)
# Use 0 as the message ID to fetch all recent messages (no prior state)
echo '{"123": 42, "-1001666847309": 89508544512}' | tg sync

# Override all HWMs with a date-based cutoff (for reconciliation sweeps)
echo '{"123": 0, "-1001666847309": 0}' | tg sync --reconcile-days 7

# Limit messages per chat (default: 1000)
echo '{"123": 0}' | tg sync --limit 500

# Oldest-first: the OLDEST 100 messages above each HWM, ascending
echo '{"123": 42, "-1001666847309": 0}' | tg sync --oldest-first --limit 100
```

Output is always JSON, keyed by chat ID. Each value is an array of messages or an error object (or, with `--report-deleted`, the deleted-chat object below):

```json
{
  "123": [{"id": 43, "chat_id": 123, "sender": "Alice", "text": "hello", ...}],
  "-1001666847309": [],
  "999": {"error": "Chat not found"}
}
```

The HWM boundary message itself is excluded from results (it was already consumed). Exit code is 0 if all chats succeeded, 1 if any chat had an error (successful results are still in the output).

#### Which messages: `--oldest-first`

By default each chat's array holds the **newest** `--limit` messages above the HWM, newest
first. With more than `--limit` messages above the HWM, the older ones are not returned at
all — so a caller that advances its HWM to the highest id it received skips them for good
(a 2-hour outage with 250 new messages loses 150; a chat synced from HWM `0` only ever gets
its newest `--limit`).

`--oldest-first` (socket: `"oldest_first": true`) returns the **oldest** `--limit` messages
with id > HWM instead, in **ascending** id order. HWM `0` starts at the chat's first message.
Advancing the HWM to the last id returned and asking again pages through any gap without
losing a message; an empty array means the chat is caught up. Memory is bounded by `--limit`
per chat — it steps forward through TDLib's history rather than loading the gap, unlike
`tg messages --oldest-first`, which reads the whole window.

```bash
echo '{"-1001666847309": 89508544512}' | tg sync --oldest-first --limit 100
# → {"-1001666847309": [{"id": 89509593088, ...}, {"id": 89510641664, ...}, ...]}  ascending
```

```json
{"id": "1", "cmd": "sync", "args": {"hwm": {"-1001666847309": 89508544512}, "limit": 100, "oldest_first": true}}
```

`--oldest-first` cannot be combined with `--reconcile-days` (a reconcile sweep is
newest-first by design): the CLI rejects the pair, and the socket answers `ok: false`.
`sync` does not reject unknown `args` keys, so a daemon older than 0.9.0 ignores
`oldest_first` and answers newest-first — check `tg --version` before relying on it.

#### Deleted chats: `--report-deleted`

An empty array cannot tell a quiet chat from one the account has deleted: both have nothing
new to return. With `--report-deleted` (socket: `"report_deleted": true`, since 0.10.0) a
**private** chat whose fetch came back empty is also checked, and a deleted one answers an
object instead of `[]`:

```bash
echo '{"123": 42, "456": 42}' | tg sync --oldest-first --report-deleted
# → {"123": {"chat_deleted": true}, "456": []}
```

`{"chat_deleted": true}` means the chat now holds no messages at all, so every message a
caller stored from it is deleted too, however old. It is reported only when all of these hold
— the state Telegram leaves a private chat in once you delete it:

- the chat is a private chat (a group you left is never reported);
- it belongs to no chat list (Main, Archive or any folder);
- it has no last message, and reading its history from the end comes back empty;
- the first two still hold after that read.

An error anywhere is reported as `{"error": ...}`, never as a deletion. A chat that receives
a new message after being deleted is back in a list, and reads as an ordinary chat again.
Without the flag the output is exactly as before. It goes with every mode.

### Bot markers

Every JSON surface carries Telegram's own bot flag, so consumers never have to guess from a display name (a person can be surnamed "Talbot"; a bot can be named anything):

- `sender_is_bot` on each message (`tg messages --json`, `tg sync`)
- `is_bot` on each chat (`tg chats --json`, `tg groups --json`, `tg unread --json`), contact (`tg search --json`) and user (`tg whoami --json`)

The value is `true` or `false` when `tg` could determine it, and `null` when it could not. `null` means unknown, never "not a bot": the sender's user object was unreadable (the same case that leaves `sender` as `"Unknown"`), the chat has no single user counterpart (groups and channels), or the payload came from a `tg` older than 0.4.4. A message sent by a channel or group rather than by a user account is `false` — a chat sender carries no bot marker either way. Deleted and inaccessible accounts also report `false`: Telegram reports them as `userTypeDeleted`/`userTypeUnknown` and no longer says whether they were bots.

### Channels (since 0.13.0)

Each chat from `tg chats --json`, `tg groups --json`, `tg unread --json` and the server's
`chats`/`groups`/`unread` carries `is_channel`, beside `is_bot`:

```json
{"id": -1001234567890, "name": "Town Feed", "is_bot": null, "is_channel": true, "unread_count": 3, "last_message": "…"}
```

- **`true` for a channel**, a one-way feed: TDLib's `chatTypeSupergroup` with `is_channel`.
  `false` for everything else: a private chat, a basic group, a secret chat, and a supergroup
  that is not a channel (a forum and a broadcast group are supergroups).
- **Always `true` or `false`, never `null`.** Unlike `is_bot` it takes no lookup that can fail:
  it is read off the chat's own type.
- **`tg groups` lists channels, as it always has**, beside basic groups and supergroups; the key
  is what tells them apart. `tg chats` lists private chats only, so there it is always `false`.
  There is no `channels` command and no flag to filter by it, and the table and plain-text
  output do not show it.
- **A `tg serve` older than 0.13.0 leaves the key out.** `tg`'s own CLI reads a missing key as
  `false`, so `tg groups --json` through such a server prints `false` for a channel too: check
  the server's `tg --version` before relying on it.

### Every chat: `--all` (since 0.22.0)

`tg chats --all` and `tg groups --all`, and the server's `chats`/`groups` with `"all": true`,
list every chat of their kind: the Main list and the Archive, with no limit. Each row then
carries `archived`:

```json
{"id": 42, "name": "Old Classmate", "is_bot": false, "is_channel": false, "unread_count": 0, "archived": true}
```

- **`true` for a chat in the Archive, `false` for one in Main.** Main's rows come first, in
  Telegram's order, then the Archive's. A chat folder holds only chats of these two lists, so
  this is every chat the account has. A chat in both (Telegram allows neither) is listed once,
  as Main's.
- **Only `all` sets the key.** Without it, `chats` and `groups` answer as they always have:
  Main's first `limit` rows (default 50), no `archived`. `unread` has no `all`.
- **`all` ignores `limit`.** The CLI refuses the two together; the server reads `limit` only
  without `all`.
- **Both lists are loaded whole first**: from Telegram the first time in a server session, the
  server's other requests waiting meanwhile, and from TDLib's memory after that. A chat a list
  names that cannot be read fails the request rather than leaving its row out.
- **A `tg serve` older than 0.22.0 ignores `all`**: it answers Main's first `limit` rows with no
  `archived`. Check the server's `tg --version` before relying on it.
- The table and plain-text output do not show `archived`.

### A message's `text`, and its caption

`text` on each message from `tg messages --json`, `tg message --json`, `tg sync` and the
server's `messages`/`message`/`sync`, and `last_message` on a chat row, is the message's words.
A photo, a video, a file, an animation, an audio file, a voice note, a video note and paid media
say what they carry in brackets, and a caption takes the measures' place there:

| `content_type` | without a caption | with one |
|---|---|---|
| `photo` | `[Photo: 1280x960]`, `[Photo]` without a size | `[Photo: <caption>]` |
| `video` | `[Video: 1280x720 0:14]` | `[Video: <caption>]` |
| `document` | `[Document: <file name>]`, `[Document]` without one | `[Document: <caption>]` |
| `animation` | `[Animation: 320x240 0:03]` | `[Animation: <caption>]` (since 0.14.0) |
| `audio` | `[Audio: <title, else file name, else "Audio"> (1:05)]` | `[Audio: <caption>]` (since 0.14.0) |
| `voice` | `[Voice: 0:42]` | `[Voice: <caption>]` (since 0.14.0) |
| `video_note` | `[Video note: 0:15]` | none: Telegram gives a video note no caption |
| `paid_media` | `[Paid media: 25 stars]`, its price | `[Paid media: <caption>]` (since 0.16.0) |

- **A caption is inserted as written**, line breaks included. One of whitespace alone is no
  caption.
- **Read the measures from `content`, never from `text`.** `content` carries the caption and the
  measures (`width`, `height`, `duration_seconds`, an audio file's `title`) whether or not `text`
  shows them, and a caption can look like the measures it replaces: `[Voice: 0:42]` is also a
  voice note captioned "0:42". A caption changes nothing else: `content_type`, `download_files`
  and the measures in `content` are the same with one and without.
- **A `tg` older than 0.14.0 kept an animation's, an audio file's and a voice note's caption in
  `content.caption` alone**: its `text` held the measures, caption or not. **Before 0.16.0 paid
  media were `Paid media (25 stars)`**, unbracketed, caption or not. A caption edited
  later changes `text` and moves `edit_date`, as any edit does.

`marks` (since 0.19.0; left out when empty) is the formatting of `text`, from Telegram's entities:
`[{"k":"bold","at":8,"len":8}, {"k":"link","at":0,"len":4,"url":"https://example.com"}]`. `k` is
`bold`, `italic`, `strike`, `code` or `link` (`url` on a link alone, http, https or mailto); `at`
and `len` count **UTF-8 bytes of `text`**, so a caption's marks count past its bracket (`[Photo: `).
Other entities (plain URLs, mentions, hashtags, underline, spoilers, quotes, custom emoji) make no
mark. Ordered by `at`, the longer first, at most 500.

### A shared contact

A contact card shared in a chat, by Lars or to him, is `content_type: "contact"`, and its
`content` holds the whole card:

```json
{"content_type": "contact", "text": "[Contact: Olga Marsh (+15555550147)]",
 "content": {"kind": "contact", "phone_number": "+15555550147", "first_name": "Olga",
             "last_name": "Marsh", "user_id": 777000123, "vcard": null,
             "usernames": ["olga_marsh", "olga_m"]}}
```

- `phone_number` and `first_name` as on the card; `last_name` and `vcard` `null` when it has none;
  `user_id` the Telegram user the card names, `0` when it names none.
- **`usernames` (since 0.20.0)**: that user's active usernames, in Telegram's order (the first is
  the primary one), each opening `https://t.me/<username>`. They are **read when the message is
  read, not when it was shared**: reading an old message again gives the user's usernames as of
  now. The key is absent when there are none: the user has none, `user_id` is `0`, TDLib does not
  know the user (`tg` then logs a warning to stderr naming the chat and the message), or the
  payload came from a `tg` older than 0.20.0. Disabled usernames are not listed.
- Every listing carries them: `tg messages --json`, `tg message --json`, `tg sync` and the
  server's `messages`/`message`/`sync`. `tg download`'s report gives the card without them.
- `text` stays `[Contact: <first> <last> (<phone>)]`; the usernames are never in it.

### A poll, a venue, a location and an album (since 0.25.0)

`content` holds what a poll, a venue and a location say beyond their `text`:

```json
{"content_type": "poll", "text": "[Poll: Where do we eat on Friday?]",
 "content": {"kind": "poll", "question": "Where do we eat on Friday?", "option_count": 3,
             "options": [{"text": "Trattoria Sole", "voter_count": 5},
                         {"text": "Sushi Bar", "voter_count": 0},
                         {"text": "Pizzeria Nord", "voter_count": 3}],
             "total_voter_count": 8, "is_anonymous": false, "is_closed": true, "poll_type": "regular"}}
{"content_type": "venue", "text": "Venue: Trattoria Sole, Via Roma 12, Milano",
 "content": {"kind": "venue", "title": "Trattoria Sole", "address": "Via Roma 12, Milano",
             "latitude": 45.4642, "longitude": 9.19, "provider": "foursquare"}}
{"content_type": "location", "text": "[Location: 45.46420, 9.19000]",
 "content": {"kind": "location", "latitude": 45.4642, "longitude": 9.19, "horizontal_accuracy": 0.0,
             "live_period": 900, "expires_in": 600, "heading": 0, "proximity_alert_radius": 0}}
```

- **A poll's `options` (since 0.25.0)**: each answer and its voters, in Telegram's order.
  Telegram counts an option's voters for this account only once it voted or the poll closed:
  until then every `voter_count` is `0`, while `total_voter_count` counts. `poll_type` is
  `regular` or `quiz`. A `tg` older than 0.25.0 writes no `options`.
- **New votes ring `message_edited`** on a subscription while TDLib holds the poll's message:
  read it again with [`message`](#one-message-message-since-0120). A vote moves no `edit_date`.
- **A location is live** when `live_period` is above `0` (seconds; `2147483647` is "until
  stopped"); a static one has `0`. A venue has its `latitude` and `longitude` always.
- **`media_album_id` (since 0.25.0)**, on every message from `tg messages --json`, `tg message
  --json`, `tg sync` and the server's `messages`/`message`/`sync`: the album the message is a part
  of, the same id on each of its parts (photos, videos, audios or documents sent together).
  Absent for a message in no album.

### Reply targets (since 0.8.0)

Each message from `tg messages --json`, `tg sync` and the server's `messages`/`sync` carries
`reply_to_message_id` when it is a native reply to another message **in the same chat**:

```json
{"id": 963641344, "chat_id": -1009876543210, "reply_to_message_id": 962592768, ...}
```

The id is a TDLib message id in the message's own `chat_id`, so `(chat_id, reply_to_message_id)`
names the replied message. The key is **absent** for a message that is not a reply, and also for a
reply that cannot be named that way:

- a reply to a message in **another chat** (TDLib's `messageReplyToMessage.chat_id` differs — the
  Replies chat, a quote from elsewhere). The bare id would name an unrelated message of this chat
  to any consumer that keys messages on `(chat_id, id)`, so it is dropped rather than reported.
- a reply into an **unknown chat** (TDLib reports both ids as `0`).
- a reply to a **story** (`messageReplyToStory`): a story is not a message.

A payload from a `tg` older than 0.8.0 never carries the key, reply or not.

### Reactions (since 0.12.0)

Each message from `tg messages --json`, `tg message --json`, `tg sync` and the server's
`messages`/`message`/`sync` carries `reactions` when it has any, one entry per emoji in
Telegram's order:

```json
{"id": 962592768, "chat_id": -1009876543210, ..., "reactions": [
  {"emoji": "👍", "count": 3, "chosen": true,
   "recent_senders": [{"id": 5550101, "name": "Giulia Ferraro"}, {"id": 5550102, "name": "Paolo Conti"}]},
  {"emoji": "❤", "count": 12, "chosen": false, "recent_senders": []}
]}
```

| key | |
|---|---|
| `emoji` | the emoji as Telegram holds it. Its own reactions carry no variation selector (its heart is the bare `U+2764`); a custom emoji is spelled as its sticker spells the emoji it stands for, which may carry one |
| `count` | everyone who reacted with it, the account included |
| `chosen` | the account itself reacted with it |
| `recent_senders` | the **other** people Telegram names, at most three; always present, `[]` when it names none |
| `recent_senders[].id` | the user's id, as `sender_id` on a message; `null` for a reaction made as a chat (a channel, a group's anonymous admin) |
| `recent_senders[].name` | the user's display name or the chat's title; absent when TDLib does not know it |

- **The key is absent** for a message without reactions, and in a payload from a `tg` older than
  0.12.0.
- **Compare emoji without `U+FE0F`.** Telegram's "❤" and a keyboard's "❤️" are one emoji, and
  both spellings occur here: of 280 entries read on 2026-10-06, one, a custom emoji, carried the
  selector. `tg` already lists two reactions that differ only by it as one entry.
- **The account is never in `recent_senders`**: `chosen` says it reacted. So
  `count - (chosen ? 1 : 0) - recent_senders.length` is the number of reactions nobody is named
  for. Telegram names at most three people per emoji and none in a large group.
- **A custom emoji is listed under the standard emoji it stands for** (`getCustomEmojiStickers`,
  which TDLib answers from its cache once it has seen the emoji) and joins that emoji's own entry
  when the message has one. One that names no emoji, or cannot be looked up within 5 s, is left
  out, with the reason on stderr.
- **Paid reactions are left out.**
- **In Saved Messages** reactions are the account's own tags, and are listed like any reaction.

**These are the reactions TDLib holds.** Telegram sends a reaction change on its own only where
it concerns the account:

- **A one-to-one chat:** every change arrives. TDLib itself never polls there; it relies on
  Telegram sending them.
- **A group or supergroup:** a reaction **to one of the account's own messages** arrives
  (Telegram's API: "Message authors will receive an updateMessageReactions update when a user
  reacts to their message"), and so does the account's own reaction made through `tg`. Whether
  the account's own reaction made on another device arrives is not established. A reaction
  between other people is not sent: a Telegram app polls the messages on its screen for those.

**`tg serve` polls them (since 0.15.0)**, as an app polls its screen: each basic group and
supergroup (not a channel) that allows reactions and has a message from the last seven days is
opened, its newest messages of those seven days (at most 100, from TDLib's own copy) are reported
as viewed, and it is closed again. TDLib asks Telegram for their reactions, and each change rings
`message_reactions` like any other. A group is polled every 5 minutes while its last message is at
most an hour old, every 20 while it is at most a day old, and hourly up to seven days.

- **Nothing is marked read.** The messages are reported as seen in a notification
  (`messageSourceNotification`, `force_read: false`), which TDLib reads nothing for, and a live
  location, which it would, is never reported. Each poll compares the chat's unread messages,
  mentions and reactions just before and just after; a drop stops the poll until `tg serve`
  restarts.
- **The account does not go online.** `tg` never sets TDLib's `online` option.
- **`TG_REACTION_POLL=off`** in `tg serve`'s environment turns it off (unset or `on`: on).
- Without `tg serve` (a one-off `tg` command) nothing is polled, and `reactions` is what TDLib last
  received, which for other people's reactions to other people's messages in a group may be
  nothing. Reading a message again (`message`, `sync --reconcile-days`) answers from that copy.

## Testing

```bash
cargo test              # Run all tests
cargo test cli::tests   # Run CLI tests only
cargo clippy            # Lint
cargo fmt               # Format
```

## License

MIT
