//! Shared serve-protocol primitives: socket path resolution, request/response
//! envelopes, the event frames a subscription carries, and the command
//! dispatcher. Used by both the server (`commands/serve.rs`) and the
//! client-side proxy (`serve_client.rs`).

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tdlib_rs::enums::Update;

use crate::client::TelegramClient;
use crate::commands::send::Sending;
use crate::commands::{
    block, chats, delete_chat, download, groups, leave_chat, mark_read, mark_unread, message,
    messages, react, report_chat, search, send, sync, unread, user, whoami,
};
use crate::credentials::tg_data_dir;
use crate::error::{Result, TdLibError, TgError};
use crate::media_send::MediaSend;
use crate::user_profile::UserProfile;

/// Resolve the Unix socket path for `tg serve`.
///
/// - `TG_SERVE_SOCKET=/explicit/path` → use that path verbatim.
/// - `TG_SERVE_SOCKET=` (set but empty) → return `None` (disabled).
/// - `XDG_RUNTIME_DIR` set → `$XDG_RUNTIME_DIR/tg.sock`.
/// - Otherwise → `dirs::data_dir()/tg/serve.sock` (or `tg_data_dir()` fallback).
pub fn socket_path() -> Option<PathBuf> {
    match std::env::var_os("TG_SERVE_SOCKET") {
        Some(v) if v.is_empty() => None,
        Some(v) => Some(PathBuf::from(v)),
        None => {
            if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
                && !dir.is_empty()
            {
                Some(PathBuf::from(dir).join("tg.sock"))
            } else {
                Some(tg_data_dir().join("serve.sock"))
            }
        }
    }
}

/// The variable naming the read socket: a second listener, beside the one
/// [`socket_path`] resolves, that serves only [`READ_COMMANDS`] (since 0.21.0).
pub const READ_SOCKET_ENV: &str = "TG_SERVE_READ_SOCKET";

/// The read socket's path, verbatim from [`READ_SOCKET_ENV`]. Unset or empty:
/// `tg serve` binds no read socket.
pub fn read_socket_path() -> Option<PathBuf> {
    std::env::var_os(READ_SOCKET_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// What the read socket serves: every command that changes nothing in a chat.
/// `download` writes a file into the daemon's download directory, never to a
/// chat, so it is here. `send`, `react`, `mark_read`, `mark_unread`,
/// `delete_chat`, `report_chat`, `block` and `leave_chat` are not, and neither
/// is a command added later until it is listed here.
pub const READ_COMMANDS: &[&str] = &[
    "whoami",
    "chats",
    "groups",
    "unread",
    "search",
    "messages",
    "message",
    "user",
    "download",
    "sync",
    SUBSCRIBE_CMD,
];

/// Which commands a connection may issue, by the socket it came in on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// The socket [`socket_path`] resolves: every command.
    Full,
    /// The read socket ([`READ_SOCKET_ENV`]): [`READ_COMMANDS`] only.
    Read,
}

impl Access {
    pub fn allows(self, cmd: &str) -> bool {
        match self {
            Access::Full => true,
            Access::Read => READ_COMMANDS.contains(&cmd),
        }
    }
}

/// Incoming request envelope: `{"id": ..., "cmd": ..., "args": ...}`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RequestEnvelope {
    /// Opaque correlation token, echoed back on the matching response.
    #[serde(default)]
    pub id: serde_json::Value,
    pub cmd: String,
    #[serde(default)]
    pub args: serde_json::Value,
}

/// Outgoing response envelope. Either `{"ok": true, "result": ...}` or
/// `{"ok": false, "error": "..."}`, with `id` always echoed.
///
/// One failure carries BOTH: a media `send` that put some elements in the
/// recipient's chat and then could not finish answers `ok: false` with the
/// error *and* a `result` holding the per-element record (see
/// [`ResponseEnvelope::err_with_result`]). `ok` keeps its meaning — the
/// request did not do what was asked — so a caller that reads only `ok` is
/// never told a failure succeeded; what it gains is the ability to learn which
/// elements arrived instead of assuming none did.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseEnvelope {
    pub id: serde_json::Value,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
    /// A failure's reason as a word, beside its sentence, where the caller
    /// acts on why (since 0.17.0): the refusals of `delete_chat`,
    /// `report_chat`, `block` and `leave_chat`. Absent from every other
    /// answer, so an answer without one is the bytes it always was.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub code: Option<String>,
    /// TDLib's own error beside a `refused` code (since 0.23.0): its code and
    /// message as TDLib gave them. Absent from every other answer.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tdlib: Option<TdLibError>,
}

impl ResponseEnvelope {
    pub fn ok(id: serde_json::Value, value: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(value),
            error: None,
            code: None,
            tdlib: None,
        }
    }

    pub fn err(id: serde_json::Value, message: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(message.into()),
            code: None,
            tdlib: None,
        }
    }

    /// A refusal: nothing was done, and `code` says why in a word the caller
    /// acts on.
    pub fn refused(id: serde_json::Value, code: &str, message: impl Into<String>) -> Self {
        Self {
            code: Some(code.to_string()),
            ..Self::err(id, message)
        }
    }

    /// A failure that still has something to report: the request did not do
    /// what was asked, and `result` says what it nonetheless did.
    pub fn err_with_result(
        id: serde_json::Value,
        message: impl Into<String>,
        value: serde_json::Value,
    ) -> Self {
        Self {
            id,
            ok: false,
            result: Some(value),
            error: Some(message.into()),
            code: None,
            tdlib: None,
        }
    }
}

/// The `cmd` that turns a connection into a subscription. After its ack the
/// connection carries only [`StreamEvent`] frames, until the peer closes it.
pub const SUBSCRIBE_CMD: &str = "subscribe";

/// How often a subscription writes a `heartbeat` frame. The heartbeat is what
/// finds a peer that went away without closing: its write fails, and the
/// subscription ends.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// The reply to `subscribe`, written once the subscriber is already attached
/// to the update channel — so no event after the ack can be missed.
pub fn subscribe_ack(id: serde_json::Value) -> ResponseEnvelope {
    ResponseEnvelope::ok(id, serde_json::json!({"subscribed": true}))
}

/// An unsolicited frame on a subscribed connection, in the shape the protocol
/// reserved for them: `{"event": "<name>", "data": {...}}`, one per line.
///
/// A message's frame is a doorbell, not a record: it names a chat and a
/// message and carries no content. A consumer that wants the message fetches
/// it (`sync`, or `message` for one that lies below its cursor), so a frame it
/// missed costs latency, never data — which is why `lagged` reports only how
/// many were skipped. `user_profile` is the one record: the profile itself, in
/// the shape `user` answers.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum StreamEvent {
    /// `updateNewMessage`. `message_id` can be the temporary id of a message
    /// this account is still sending; the confirmed id follows as
    /// `chat_last_message`.
    NewMessage { chat_id: i64, message_id: i64 },
    /// `updateMessageContent` or `updateMessageEdited`. One edit usually
    /// raises both, so a consumer sees two frames for it.
    MessageEdited { chat_id: i64, message_id: i64 },
    /// `updateDeleteMessages` with `is_permanent && !from_cache` only: the
    /// other combinations describe messages that still exist.
    MessagesDeleted { chat_id: i64, message_ids: Vec<i64> },
    /// `updateChatLastMessage`. `message_id` is `null` when TDLib no longer
    /// knows the chat's last message, and while it does not, new messages can
    /// arrive with no `updateNewMessage` — so this frame rings for them.
    ChatLastMessage {
        chat_id: i64,
        message_id: Option<i64>,
    },
    /// `updateMessageInteractionInfo`: the message's reactions may have
    /// changed. Telegram does not move a message's edit date for a reaction,
    /// so nothing else rings for one. TDLib sends the same update for a
    /// channel post's view and forward counters and a discussion thread's
    /// reply count, so a consumer compares the reactions it reads (`message`)
    /// with the ones it holds.
    MessageReactions { chat_id: i64, message_id: i64 },
    /// `updateUser`: TDLib sends one before it first hands out a user's id
    /// and again whenever anything of the user's changes, so it also rings
    /// for a photo or an emoji status. Not for `userTypeUnknown`, TDLib's
    /// placeholder for a user it knows nothing of but the id: its empty names
    /// are no profile, and the user's own update follows once TDLib loads it.
    /// After `lagged`, a consumer that must be current reads the users it
    /// holds again (`user`).
    UserProfile(UserProfile),
    /// The subscriber fell behind the update channel and `skipped` updates
    /// were dropped for it. Any of them may have been an event.
    Lagged { skipped: u64 },
    /// Written every [`HEARTBEAT_INTERVAL`], so a peer that vanished is found
    /// by the failed write.
    Heartbeat {},
}

impl StreamEvent {
    /// The event a TDLib update rings, or `None` for the updates a subscriber
    /// is not told about.
    pub fn from_update(update: &Update) -> Option<Self> {
        match update {
            Update::NewMessage(u) => Some(Self::NewMessage {
                chat_id: u.message.chat_id,
                message_id: u.message.id,
            }),
            Update::MessageContent(u) => Some(Self::MessageEdited {
                chat_id: u.chat_id,
                message_id: u.message_id,
            }),
            Update::MessageEdited(u) => Some(Self::MessageEdited {
                chat_id: u.chat_id,
                message_id: u.message_id,
            }),
            Update::DeleteMessages(u) if u.is_permanent && !u.from_cache => {
                Some(Self::MessagesDeleted {
                    chat_id: u.chat_id,
                    message_ids: u.message_ids.clone(),
                })
            }
            Update::ChatLastMessage(u) => Some(Self::ChatLastMessage {
                chat_id: u.chat_id,
                message_id: u.last_message.as_ref().map(|m| m.id),
            }),
            // Whatever the info holds, absent included: the last reaction
            // taken back leaves none, and that must ring too.
            Update::MessageInteractionInfo(u) => Some(Self::MessageReactions {
                chat_id: u.chat_id,
                message_id: u.message_id,
            }),
            Update::User(u) if !matches!(u.user.r#type, tdlib_rs::enums::UserType::Unknown) => {
                Some(Self::UserProfile(UserProfile::from_user(&u.user)))
            }
            _ => None,
        }
    }

    /// The frame as it goes on the wire: one line of JSON, `\n`-terminated.
    pub fn to_line(&self) -> Result<String> {
        let mut line = serde_json::to_string(self)?;
        line.push('\n');
        Ok(line)
    }
}

/// What a request comes to where it needs the client no more.
pub enum Dispatched {
    Answered(ResponseEnvelope),
    /// A `send` whose files TDLib is uploading, for up to more than an hour.
    Uploading {
        id: serde_json::Value,
        send: MediaSend,
    },
}

impl Dispatched {
    /// The response, once there is one. When `stop` resolves an upload is
    /// waited for no longer, and answered as not confirmed.
    pub async fn response(self, stop: impl Future<Output = ()>) -> ResponseEnvelope {
        match self {
            Self::Answered(response) => response,
            Self::Uploading { id, send } => {
                respond(id, send.confirmed(stop).await.and_then(to_value))
            }
        }
    }
}

fn respond(id: serde_json::Value, result: Result<serde_json::Value>) -> ResponseEnvelope {
    match result {
        Ok(value) => ResponseEnvelope::ok(id, value),
        Err(e) => error_response(id, e),
    }
}

/// Turn a handler error into a response, attaching the structured record when
/// the error carries one.
fn error_response(id: serde_json::Value, e: TgError) -> ResponseEnvelope {
    let message = e.to_string();
    if let Some(code) = e.code() {
        return ResponseEnvelope {
            tdlib: e.tdlib_error().cloned(),
            ..ResponseEnvelope::refused(id, code, message)
        };
    }
    match e.partial_send() {
        None => ResponseEnvelope::err(id, message),
        Some(partial) => match serde_json::to_value(partial) {
            Ok(value) => ResponseEnvelope::err_with_result(id, message, value),
            // Unreachable for a plain data struct, but a record that cannot be
            // serialised must not vanish: the caller would read the failure as
            // "nothing was delivered" and resend what is already delivered.
            Err(serialise) => ResponseEnvelope::err(
                id,
                format!(
                    "{message} (and the per-element record could not be serialised: {serialise} — do NOT resend blindly; check the chat)"
                ),
            ),
        },
    }
}

/// Dispatch a single request against a TelegramClient, for as long as it needs
/// one: what is left of a send with files is [`Dispatched::response`]'s. Always
/// comes to a response (errors are reported in-band).
pub async fn dispatch<C: TelegramClient>(client: &C, env: RequestEnvelope) -> Dispatched {
    let id = env.id.clone();
    let result: Result<serde_json::Value> = match env.cmd.as_str() {
        "whoami" => execute(env.args, |r| whoami::handle(client, r)).await,
        "chats" => execute(env.args, |r| chats::handle(client, r)).await,
        "groups" => execute(env.args, |r| groups::handle(client, r)).await,
        "unread" => execute(env.args, |r| unread::handle(client, r)).await,
        "search" => execute(env.args, |r| search::handle(client, r)).await,
        "messages" => execute(env.args, |r| messages::handle(client, r)).await,
        "message" => execute(env.args, |r| message::handle(client, r)).await,
        "user" => execute(env.args, |r| user::handle(client, r)).await,
        "send" => match begin_send(client, env.args).await {
            Ok(Sending::Uploading(send)) => return Dispatched::Uploading { id, send },
            Ok(Sending::Done(result)) => to_value(result),
            Err(e) => Err(e),
        },
        "react" => execute(env.args, |r| react::handle(client, r)).await,
        "download" => execute(env.args, |r| download::handle(client, r)).await,
        "mark_read" => execute(env.args, |r| mark_read::handle(client, r)).await,
        "mark_unread" => execute(env.args, |r| mark_unread::handle(client, r)).await,
        "delete_chat" => execute(env.args, |r| delete_chat::handle(client, r)).await,
        "report_chat" => execute(env.args, |r| report_chat::handle(client, r)).await,
        "block" => execute(env.args, |r| block::handle(client, r)).await,
        "leave_chat" => execute(env.args, |r| leave_chat::handle(client, r)).await,
        "sync" => execute(env.args, |r| sync::handle(client, r)).await,
        SUBSCRIBE_CMD => Err(TgError::Other(
            "subscribe turns the connection into an event stream, so only `tg serve`'s connection loop can answer it"
                .to_string(),
        )),
        "auth" | "auth_bot" | "auth_status" => Err(TgError::Other(
            "auth is not available over `tg serve`; stop the serve process and run `tg auth` directly"
                .to_string(),
        )),
        other => Err(TgError::Other(format!("unknown command: {other}"))),
    };

    Dispatched::Answered(respond(id, result))
}

async fn begin_send<C: TelegramClient>(client: &C, args: serde_json::Value) -> Result<Sending> {
    send::begin(client, request(args)?).await
}

async fn execute<R, T, Fut>(
    args: serde_json::Value,
    handler: impl FnOnce(R) -> Fut,
) -> Result<serde_json::Value>
where
    R: serde::de::DeserializeOwned,
    T: serde::Serialize,
    Fut: std::future::Future<Output = Result<T>>,
{
    to_value(handler(request(args)?).await?)
}

fn request<R: serde::de::DeserializeOwned>(args: serde_json::Value) -> Result<R> {
    // Treat `null` and missing `args` as an empty object so commands whose
    // fields all have `#[serde(default)]` can be invoked with no args while
    // commands with required fields still error if those are missing.
    let args = if args.is_null() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        args
    };
    serde_json::from_value(args).map_err(|e| TgError::Other(format!("invalid args: {e}")))
}

fn to_value<T: serde::Serialize>(result: T) -> Result<serde_json::Value> {
    serde_json::to_value(result).map_err(|e| TgError::Other(format!("serialization error: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::mock::MockClient;
    use crate::user_profile::fixtures::tdlib_user;
    use serde_json::json;
    use tdlib_rs::enums::Update;

    /// [`super::dispatch`] to its response.
    async fn dispatch<C: TelegramClient>(client: &C, env: RequestEnvelope) -> ResponseEnvelope {
        let dispatched = super::dispatch(client, env).await;
        dispatched.response(std::future::pending()).await
    }

    fn req(id: &str, cmd: &str, args: serde_json::Value) -> RequestEnvelope {
        RequestEnvelope {
            id: json!(id),
            cmd: cmd.to_string(),
            args,
        }
    }

    #[tokio::test]
    async fn dispatch_whoami_returns_user() {
        let client = MockClient::default();
        let res = dispatch(&client, req("1", "whoami", serde_json::Value::Null)).await;
        assert!(res.ok);
        assert_eq!(res.id, json!("1"));
        let r = res.result.unwrap();
        assert_eq!(r["id"], 42);
        assert_eq!(r["first_name"], "John");
    }

    #[tokio::test]
    async fn dispatch_chats_uses_limit_default() {
        let client = MockClient::default();
        let res = dispatch(&client, req("2", "chats", json!({}))).await;
        assert!(res.ok);
        let arr = res.result.unwrap();
        assert!(arr.is_array());
    }

    #[tokio::test]
    async fn dispatch_chats_and_groups_with_all_list_archive_too() {
        let client = MockClient::default();
        let marks = |res: ResponseEnvelope| -> Vec<(i64, bool)> {
            assert!(res.ok, "{:?}", res.error);
            res.result
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row["id"].as_i64().unwrap(),
                        row["archived"].as_bool().unwrap(),
                    )
                })
                .collect()
        };

        let chats = dispatch(&client, req("4", "chats", json!({"all": true, "limit": 1}))).await;
        assert_eq!(marks(chats), vec![(1, false), (2, false), (3, true)]);
        let groups = dispatch(&client, req("5", "groups", json!({"all": true}))).await;
        assert_eq!(
            marks(groups),
            vec![(100, false), (-1001234567890, false), (101, true)]
        );
    }

    #[tokio::test]
    async fn dispatch_chats_without_all_answers_as_before() {
        let client = MockClient::default();
        let res = dispatch(&client, req("6", "chats", json!({"limit": 1}))).await;
        assert!(res.ok, "{:?}", res.error);
        assert_eq!(
            res.result.unwrap(),
            json!([{"id": 1, "name": "John Doe", "is_bot": false, "is_channel": false, "unread_count": 2, "last_message": "Hello!"}])
        );
    }

    #[tokio::test]
    async fn dispatch_unknown_command_returns_error() {
        let client = MockClient::default();
        let res = dispatch(&client, req("3", "nope", serde_json::Value::Null)).await;
        assert!(!res.ok);
        let err = res.error.unwrap();
        assert!(err.contains("unknown command"));
        assert!(err.contains("nope"));
    }

    #[tokio::test]
    async fn dispatch_auth_is_refused() {
        let client = MockClient::default();
        let res = dispatch(&client, req("4", "auth", serde_json::Value::Null)).await;
        assert!(!res.ok);
        assert!(res.error.unwrap().contains("auth is not available"));
    }

    #[tokio::test]
    async fn dispatch_handler_error_returns_in_band() {
        let client = MockClient::default();
        // mark_read without id or name should fail in the handler
        let res = dispatch(&client, req("5", "mark_read", json!({}))).await;
        assert!(!res.ok);
        assert!(res.error.unwrap().contains("either `id` or `name`"));
    }

    #[tokio::test]
    async fn dispatch_invalid_args_returns_error_keeping_id() {
        let client = MockClient::default();
        let res = dispatch(
            &client,
            req("6", "messages", json!({"limit": "not-a-number"})),
        )
        .await;
        assert!(!res.ok);
        assert_eq!(res.id, json!("6"));
        assert!(res.error.unwrap().contains("invalid args"));
    }

    #[tokio::test]
    async fn dispatch_send_returns_result_shape() {
        let client = MockClient::default();
        let res = dispatch(
            &client,
            req("7", "send", json!({"message": "hi", "id": 42})),
        )
        .await;
        assert!(res.ok);
        let r = res.result.unwrap();
        assert_eq!(r["chat_id"], 42);
    }

    #[tokio::test]
    async fn dispatch_send_reports_per_element_delivery_for_a_media_send() {
        // A media send's result carries the record of every element Telegram
        // confirmed, keyed by its index in the request's `files` array.
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("a.pdf");
        std::fs::write(&path, b"bytes").unwrap();

        let client = MockClient::default();
        let res = dispatch(
            &client,
            req(
                "7p",
                "send",
                json!({
                    "message": "two files",
                    "id": 42,
                    "files": [
                        {"path": path.to_string_lossy()},
                        {"path": path.to_string_lossy()},
                    ]
                }),
            ),
        )
        .await;
        assert!(res.ok, "{:?}", res.error);
        let r = res.result.unwrap();
        assert_eq!(r["elements"]["delivered"][0]["index"], 0);
        assert_eq!(r["elements"]["delivered"][1]["index"], 1);
        // The id a caller records for the send is the first element's, the one
        // carrying the caption.
        assert_eq!(r["message_id"], r["elements"]["delivered"][0]["message_id"]);
    }

    /// A request to send two small files as one message.
    fn two_files(dir: &tempfile::TempDir) -> RequestEnvelope {
        let files: Vec<serde_json::Value> = ["a.pdf", "b.pdf"]
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                std::fs::write(&path, b"bytes").unwrap();
                json!({"path": path.to_string_lossy()})
            })
            .collect();
        req(
            "m",
            "send",
            json!({"message": "two files", "id": 42, "files": files}),
        )
    }

    /// Dispatch [`two_files`] on a client that has let go of it, TDLib then
    /// announcing `updates`, and answer it as it goes on the wire.
    async fn answer_to_two_files(updates: &[Update]) -> serde_json::Value {
        let dir = tempfile::TempDir::new().unwrap();
        let client = MockClient {
            uploads_wait: true,
            ..MockClient::default()
        };
        let outcomes = client.send_outcomes.clone();
        let dispatched = super::dispatch(&client, two_files(&dir)).await;
        drop(client);
        for update in updates {
            outcomes.note(update);
        }
        let response = dispatched.response(std::future::pending()).await;
        serde_json::to_value(response).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_media_send_answers_delivered_failed_or_unknown_per_file() {
        use crate::media_send::fixtures::{delivered, failed};

        assert_eq!(
            answer_to_two_files(&[delivered(1, 900, 42), delivered(2, 901, 42)]).await,
            json!({"id": "m", "ok": true, "result": {
                "message_id": 900,
                "chat_id": 42,
                "elements": {"delivered": [
                    {"index": 0, "message_id": 900},
                    {"index": 1, "message_id": 901},
                ]},
            }})
        );
        assert_eq!(
            answer_to_two_files(&[delivered(1, 900, 42), failed(2, 42, "FILE_PARTS_INVALID")])
                .await,
            json!({"id": "m", "ok": false,
                "error": "send: 1 of 2 file(s) were not delivered; ALREADY DELIVERED, do not resend: files[0] ('a.pdf') as message 900; not delivered, safe to resend: files[1] ('b.pdf'): FILE_PARTS_INVALID",
                "result": {"chat_id": 42, "elements": {
                    "delivered": [{"index": 0, "message_id": 900}],
                    "failed": [{"index": 1, "error": "FILE_PARTS_INVALID"}],
                }},
            })
        );
        // The time for it ran out: 300 s, and one more for these few bytes.
        assert_eq!(
            answer_to_two_files(&[]).await,
            json!({"id": "m", "ok": false,
                "error": "send: 2 of 2 file(s) were still uploading after 301s; still unconfirmed and may yet be delivered — check the chat before resending: files[0] ('a.pdf'), files[1] ('b.pdf')",
                "result": {"chat_id": 42, "elements": {"unconfirmed": [0, 1]}},
            })
        );
    }

    #[tokio::test]
    async fn dispatch_send_omits_the_element_record_for_a_text_send() {
        // Back-compat, on the response side: a text send's result is exactly
        // the two keys it has always been.
        let client = MockClient::default();
        let res = dispatch(
            &client,
            req("7q", "send", json!({"message": "hi", "id": 42})),
        )
        .await;
        assert!(res.ok, "{:?}", res.error);
        assert_eq!(
            res.result.unwrap(),
            json!({"message_id": 12345, "chat_id": 42})
        );
    }

    #[test]
    fn a_partial_send_failure_answers_with_both_error_and_result() {
        // The protocol's one `ok:false` that still carries data. Without it a
        // caller has nowhere to read what arrived, reads the failure as
        // "nothing arrived", and resends files already in the recipient's chat.
        let err = TgError::PartialSend {
            message: "send: 1 of 2 file(s) were not delivered".to_string(),
            partial: Box::new(crate::output::PartialSendResult {
                chat_id: 42,
                elements: crate::output::MediaElements {
                    delivered: vec![crate::output::DeliveredElement {
                        index: 0,
                        message_id: 900,
                    }],
                    failed: vec![crate::output::FailedElement {
                        index: 1,
                        error: "PHOTO_INVALID_DIMENSIONS".to_string(),
                    }],
                    unconfirmed: vec![],
                },
            }),
        };
        let res = error_response(json!("1"), err);
        assert!(!res.ok, "a partial delivery is not a success");
        assert!(res.error.unwrap().contains("1 of 2"));
        let r = res.result.expect("a partial failure must carry its record");
        assert_eq!(
            r["elements"]["delivered"],
            json!([{"index": 0, "message_id": 900}])
        );
        assert_eq!(r["elements"]["failed"][0]["index"], 1);
        assert_eq!(r["chat_id"], 42);
    }

    #[test]
    fn an_ordinary_failure_carries_no_result() {
        // `result` on a failure means "this is what it nonetheless did". An
        // error that did nothing must not grow one, or its presence stops
        // meaning anything.
        let res = error_response(json!("1"), TgError::Other("nope".to_string()));
        assert!(!res.ok);
        assert!(res.result.is_none());
        assert!(res.code.is_none());
        // Without a code, a failure is the bytes it was before codes existed.
        assert_eq!(
            serde_json::to_value(&res).unwrap(),
            json!({"id": "1", "ok": false, "error": "nope"})
        );
        assert_eq!(res.error.unwrap(), "nope");
    }

    #[tokio::test]
    async fn dispatch_delete_chat_answers_deleted() {
        let client = MockClient::default();
        client.known_chats.lock().unwrap().insert(
            555_000_111,
            crate::client::ChatPresence {
                is_private: true,
                in_chat_list: true,
                last_message_date: Some(1_790_000_000),
            },
        );
        let res = dispatch(
            &client,
            req(
                "d1",
                "delete_chat",
                json!({"id": 555_000_111, "through": 1_790_000_000}),
            ),
        )
        .await;
        assert!(res.ok, "{:?}", res.error);
        assert!(res.code.is_none());
        assert_eq!(
            res.result.unwrap(),
            json!({"chat_id": 555_000_111, "code": "deleted"})
        );
        assert_eq!(*client.deleted_chats.lock().unwrap(), vec![555_000_111]);
    }

    #[tokio::test]
    async fn dispatch_delete_chat_refusal_carries_its_code() {
        // A caller acts on why: a chat Telegram's client does not know is done
        // with, a newer message is not. The word travels beside the sentence.
        let client = MockClient::default();
        client.known_chats.lock().unwrap().insert(
            555_000_111,
            crate::client::ChatPresence {
                is_private: true,
                in_chat_list: true,
                last_message_date: Some(1_790_000_060),
            },
        );
        let newer = dispatch(
            &client,
            req(
                "d2",
                "delete_chat",
                json!({"id": 555_000_111, "through": 1_790_000_000}),
            ),
        )
        .await;
        let unknown = dispatch(
            &client,
            req(
                "d3",
                "delete_chat",
                json!({"id": 555_000_222, "through": 1_790_000_000}),
            ),
        )
        .await;
        for (res, code) in [(&newer, "newer_messages"), (&unknown, "not_found")] {
            assert!(!res.ok);
            assert!(res.result.is_none(), "a refusal did nothing");
            assert_eq!(res.code.as_deref(), Some(code));
            assert!(res.error.as_ref().unwrap().contains("nothing was deleted"));
        }
        let wire = serde_json::to_value(&unknown).unwrap();
        assert_eq!(wire["code"], "not_found");
        assert_eq!(wire["id"], "d3");
        assert!(client.deleted_chats.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dispatch_delete_chat_refuses_unknown_args() {
        let client = MockClient::default();
        let res = dispatch(
            &client,
            req(
                "d4",
                "delete_chat",
                json!({"id": 555_000_111, "through": 1_790_000_000, "revoke": true}),
            ),
        )
        .await;
        assert!(!res.ok);
        assert!(res.error.unwrap().contains("unknown field `revoke`"));
        assert!(client.deleted_chats.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dispatch_report_chat_answers_reported_or_not_reportable() {
        // Not reportable is no failure: the caller goes on to block and delete.
        let client = MockClient::default();
        for (chat_id, can_report_spam) in [(555_000_111, true), (555_000_222, false)] {
            client.standings.lock().unwrap().insert(
                chat_id,
                crate::client::ChatStanding {
                    kind: crate::client::ChatTypeKind::Private,
                    can_report_spam,
                    is_member: true,
                },
            );
        }
        let reported = dispatch(
            &client,
            req(
                "r1",
                "report_chat",
                json!({"chat_id": 555_000_111, "reason": "spam"}),
            ),
        )
        .await;
        let not_reportable = dispatch(
            &client,
            req(
                "r2",
                "report_chat",
                json!({"chat_id": 555_000_222, "reason": "spam"}),
            ),
        )
        .await;
        assert_eq!(
            serde_json::to_value(&reported).unwrap(),
            json!({"id": "r1", "ok": true, "result": {"chat_id": 555_000_111, "code": "reported"}})
        );
        assert_eq!(
            serde_json::to_value(&not_reportable).unwrap(),
            json!({"id": "r2", "ok": true, "result": {"chat_id": 555_000_222, "code": "not_reportable"}})
        );
        assert_eq!(*client.reported_chats.lock().unwrap(), vec![555_000_111]);
    }

    #[tokio::test]
    async fn dispatch_carries_tdlibs_refusal_beside_the_refused_code() {
        let client = MockClient {
            known_senders: vec![555_000_111],
            act_refusal: Some(crate::error::TdLibError {
                code: 400,
                message: "Can't block self".to_string(),
            }),
            ..MockClient::default()
        };
        let res = dispatch(
            &client,
            req(
                "b1",
                "block",
                json!({"sender_id": 555_000_111, "block": true}),
            ),
        )
        .await;
        assert_eq!(
            serde_json::to_value(&res).unwrap(),
            json!({
                "id": "b1",
                "ok": false,
                "code": "refused",
                "tdlib": {"code": 400, "message": "Can't block self"},
                "error": "block: TDLib did not block sender 555000111: Can't block self",
            })
        );
    }

    #[tokio::test]
    async fn dispatch_block_and_leave_chat_answer_their_codes() {
        let client = MockClient {
            known_senders: vec![555_000_111],
            ..MockClient::default()
        };
        client.standings.lock().unwrap().insert(
            -1_009_876_543_210,
            crate::client::ChatStanding {
                kind: crate::client::ChatTypeKind::Supergroup,
                can_report_spam: true,
                is_member: true,
            },
        );
        let blocked = dispatch(
            &client,
            req(
                "b2",
                "block",
                json!({"sender_id": 555_000_111, "block": false}),
            ),
        )
        .await;
        assert_eq!(
            blocked.result,
            Some(json!({"sender_id": 555_000_111, "code": "unblocked"}))
        );
        let leave = || {
            req(
                "l1",
                "leave_chat",
                json!({"chat_id": -1_009_876_543_210_i64}),
            )
        };
        let left = dispatch(&client, leave()).await;
        assert_eq!(
            left.result,
            Some(json!({"chat_id": -1_009_876_543_210_i64, "code": "left"}))
        );
        let again = dispatch(&client, leave()).await;
        assert!(!again.ok);
        assert_eq!(again.code.as_deref(), Some("not_a_member"));
        assert_eq!(again.tdlib, None);
    }

    #[tokio::test]
    async fn dispatch_send_with_parse_mode_succeeds() {
        let client = MockClient::default();
        let res = dispatch(
            &client,
            req(
                "8",
                "send",
                json!({"message": "hi", "id": 42, "parse_mode": "HTML"}),
            ),
        )
        .await;
        assert!(res.ok, "{:?}", res.error);
        assert_eq!(res.result.unwrap()["chat_id"], 42);
    }

    #[tokio::test]
    async fn dispatch_send_carries_files_through_the_envelope() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("Q3 report.pdf");
        std::fs::write(&path, b"bytes").unwrap();

        let client = MockClient::default();
        let res = dispatch(
            &client,
            req(
                "7f",
                "send",
                json!({
                    "message": "here it is",
                    "id": 42,
                    "files": [{"path": path.to_string_lossy(), "kind": "file"}]
                }),
            ),
        )
        .await;
        assert!(res.ok, "{:?}", res.error);
        assert_eq!(res.result.unwrap()["chat_id"], 42);

        let media = client.media_sent.lock().unwrap();
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].1, "here it is");
        assert_eq!(media[0].3[0].display_name(), "Q3 report.pdf");
    }

    #[tokio::test]
    async fn dispatch_send_carries_a_video_and_an_audio_file_by_their_kind() {
        use crate::media::Presentation;
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("terrace.mp4");
        std::fs::write(&path, b"bytes").unwrap();

        let client = MockClient::default();
        for (kind, presentation) in [
            (
                "video",
                Presentation::Video {
                    duration: 0,
                    width: 0,
                    height: 0,
                },
            ),
            ("audio", Presentation::Audio { duration: 0 }),
        ] {
            // As Postmaster names a file it has nothing to measure with.
            let args = json!({"message": "", "id": 42, "files": [{"path": path.to_string_lossy(), "kind": kind}]});
            let res = dispatch(&client, req("7h", "send", args)).await;
            assert!(res.ok, "{:?}", res.error);
            let sent = client.media_sent.lock().unwrap();
            assert_eq!(sent.last().unwrap().3[0].presentation, presentation);
        }

        let args = json!({"message": "", "id": 42, "files": [{"path": "/nope/a.mp4", "kind": "video", "waveform": [0]}]});
        let res = dispatch(&client, req("7i", "send", args)).await;
        assert!(!res.ok);
        assert!(
            res.error
                .unwrap()
                .contains("waveform is set but kind is `video`")
        );
        assert_eq!(
            client.media_sent.lock().unwrap().len(),
            2,
            "nothing was sent"
        );
    }

    #[tokio::test]
    async fn dispatch_send_refuses_a_bad_file_in_band() {
        // A malformed attachment set comes back as a normal error response, so
        // the caller can retry; nothing is sent.
        let client = MockClient::default();
        let res = dispatch(
            &client,
            req(
                "7g",
                "send",
                json!({"message": "hi", "id": 42, "files": [{"path": "relative.pdf"}]}),
            ),
        )
        .await;
        assert!(!res.ok);
        assert!(res.error.unwrap().contains("is not absolute"));
        assert!(client.media_sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dispatch_send_rejects_an_unknown_file_field() {
        // `files[]` is as closed as `send` itself: no TDLib input type carries a
        // filename or a MIME type, so a caller that thinks it passed one must be
        // told rather than have it silently dropped.
        let client = MockClient::default();
        let res = dispatch(
            &client,
            req(
                "7h",
                "send",
                json!({
                    "message": "hi",
                    "id": 42,
                    "files": [{"path": "/tmp/a.pdf", "filename": "b.pdf"}]
                }),
            ),
        )
        .await;
        assert!(!res.ok);
        let err = res.error.unwrap();
        assert!(err.contains("unknown field `filename`"), "{err}");
    }

    #[tokio::test]
    async fn dispatch_send_rejects_unknown_arg() {
        // `send` is a closed set: an unsupported arg is refused in-band instead
        // of being dropped while `tg` still answers ok.
        let client = MockClient::default();
        let res = dispatch(
            &client,
            req(
                "9",
                "send",
                json!({"message": "hi", "id": 42, "as": "@bot"}),
            ),
        )
        .await;
        assert!(!res.ok);
        assert_eq!(res.id, json!("9"));
        let err = res.error.unwrap();
        assert!(err.contains("invalid args"), "{err}");
        assert!(err.contains("unknown field `as`"), "{err}");
    }

    #[tokio::test]
    async fn dispatch_send_refuses_a_reply_target_the_chat_does_not_hold() {
        // Over the socket, the same-chat check answers in-band and sends nothing:
        // the mock holds message 1 in chat 1 only, and 1 << 20 names nothing.
        let client = MockClient::default();
        let res = dispatch(
            &client,
            req(
                "10",
                "send",
                json!({"message": "hi", "id": 1, "reply_to": 1_i64 << 20}),
            ),
        )
        .await;
        assert!(!res.ok);
        let err = res.error.unwrap();
        assert!(err.contains("not accessible in chat 1"), "{err}");
        assert!(client.sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dispatch_send_rejects_bad_parse_mode() {
        let client = MockClient::default();
        let res = dispatch(
            &client,
            req(
                "10",
                "send",
                json!({"message": "hi", "id": 42, "parse_mode": "markdown"}),
            ),
        )
        .await;
        assert!(!res.ok);
        assert_eq!(res.id, json!("10"));
        let err = res.error.unwrap();
        assert!(err.contains("invalid parse_mode"), "{err}");
        assert!(err.contains("HTML"), "{err}");
        assert!(err.contains("MarkdownV2"), "{err}");
    }

    /// The mock's chat 1 with one more message in it, numbered as TDLib
    /// numbers a server message.
    fn client_with_a_server_message() -> MockClient {
        let mut client = MockClient::default();
        let mut m = client.messages[0].clone();
        m.id = 918 << 20;
        client.messages.push(m);
        client
    }

    #[tokio::test]
    async fn dispatch_message_returns_the_one_message() {
        let client = client_with_a_server_message();
        let res = dispatch(
            &client,
            req(
                "14",
                "message",
                json!({"chat": 1, "message": 918_i64 << 20}),
            ),
        )
        .await;
        assert!(res.ok, "{:?}", res.error);
        let r = res.result.unwrap();
        assert!(r.is_object(), "one message, not a list: {r}");
        assert_eq!(r["id"], 918_i64 << 20);
        assert_eq!(r["chat_id"], 1);
        assert!(r.get("reactions").is_none(), "no reactions, no key: {r}");
    }

    #[tokio::test]
    async fn dispatch_message_reports_a_message_that_is_not_there_in_band() {
        let client = client_with_a_server_message();
        let res = dispatch(
            &client,
            req(
                "15",
                "message",
                json!({"chat": 1, "message": 919_i64 << 20}),
            ),
        )
        .await;
        assert!(!res.ok);
        assert!(res.result.is_none());
        let err = res.error.unwrap();
        assert!(err.contains("not accessible in chat 1"), "{err}");
    }

    #[tokio::test]
    async fn dispatch_react_answers_what_the_message_shows() {
        let client = client_with_a_server_message();
        let res = dispatch(
            &client,
            req(
                "16",
                "react",
                json!({"id": 1, "message_id": 918_i64 << 20, "emoji": "👍"}),
            ),
        )
        .await;
        assert!(res.ok, "{:?}", res.error);
        assert_eq!(
            res.result.unwrap(),
            json!({"chat_id": 1, "message_id": 918_i64 << 20, "emoji": "👍", "chosen": true})
        );

        let res = dispatch(
            &client,
            req(
                "17",
                "react",
                json!({"id": 1, "message_id": 918_i64 << 20, "emoji": "👍", "remove": true}),
            ),
        )
        .await;
        assert!(res.ok, "{:?}", res.error);
        assert_eq!(
            res.result.unwrap(),
            json!({"chat_id": 1, "message_id": 918_i64 << 20, "emoji": "👍", "chosen": false})
        );
    }

    #[tokio::test]
    async fn dispatch_react_rejects_an_unknown_arg() {
        // `react` is as closed as `send`: an arg tg does not know is refused
        // in-band, and no reaction goes out.
        let client = client_with_a_server_message();
        let res = dispatch(
            &client,
            req(
                "18",
                "react",
                json!({"id": 1, "message_id": 918_i64 << 20, "emoji": "👍", "is_big": true}),
            ),
        )
        .await;
        assert!(!res.ok);
        let err = res.error.unwrap();
        assert!(err.contains("invalid args"), "{err}");
        assert!(err.contains("unknown field `is_big`"), "{err}");
        assert!(client.reaction_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dispatch_react_without_args_names_what_is_missing() {
        // What a caller sends to learn whether a daemon knows `react` at all,
        // without reacting to anything: an older tg answers "unknown command".
        let client = MockClient::default();
        let res = dispatch(&client, req("19", "react", json!({}))).await;
        assert!(!res.ok);
        let err = res.error.unwrap();
        assert!(err.contains("missing field `id`"), "{err}");
        assert!(!err.contains("unknown command"), "{err}");
        assert!(client.reaction_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dispatch_react_passes_telegrams_refusal_through() {
        let client = client_with_a_server_message();
        let res = dispatch(
            &client,
            req(
                "20",
                "react",
                json!({"id": 1, "message_id": 918_i64 << 20, "emoji": "🦄"}),
            ),
        )
        .await;
        assert!(!res.ok);
        assert!(
            res.result.is_none(),
            "a refused reaction left nothing behind"
        );
        assert!(
            res.error
                .unwrap()
                .ends_with("The reaction isn't available for the message")
        );
    }

    #[tokio::test]
    async fn dispatch_sync_oldest_first_returns_ascending_messages() {
        let client = MockClient::default();
        let res = dispatch(
            &client,
            req(
                "12",
                "sync",
                json!({"hwm": {"1": 0}, "limit": 1, "oldest_first": true}),
            ),
        )
        .await;
        assert!(res.ok, "{:?}", res.error);
        let chat = res.result.unwrap()["1"].clone();
        let ids: Vec<i64> = chat
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_i64().unwrap())
            .collect();
        let oldest = client.messages.iter().map(|m| m.id).min().unwrap();
        assert_eq!(ids, vec![oldest]);
    }

    #[tokio::test]
    async fn dispatch_sync_refuses_oldest_first_with_reconcile_days() {
        let client = MockClient::default();
        let res = dispatch(
            &client,
            req(
                "13",
                "sync",
                json!({"hwm": {"1": 0}, "oldest_first": true, "reconcile_days": 7}),
            ),
        )
        .await;
        assert!(!res.ok);
        assert!(res.error.unwrap().contains("oldest_first"));
    }

    #[tokio::test]
    async fn dispatch_other_commands_still_ignore_unknown_args() {
        // Only the requests that change a chat (`send`, `react`,
        // `delete_chat`, `report_chat`, `block`, `leave_chat`) are strict. `whoami` in particular backs the container's
        // health check, so tightening the rest has to be a conscious act.
        let client = MockClient::default();
        let res = dispatch(&client, req("11", "chats", json!({"limit": 5, "bogus": 1}))).await;
        assert!(res.ok, "{:?}", res.error);
    }

    /// A TDLib update exactly as it arrives on the wire, so each case below is
    /// read from the JSON TDLib sends rather than from a hand-built struct.
    fn update(v: serde_json::Value) -> Update {
        serde_json::from_value(v).expect("fixture is a valid TDLib update")
    }

    /// The fields of a TDLib `message` that carry no default, around the two a
    /// stream event reads.
    fn tdlib_message(chat_id: i64, id: i64) -> serde_json::Value {
        json!({
            "@type": "message",
            "id": id,
            "sender_id": {"@type": "messageSenderUser", "user_id": 7},
            "chat_id": chat_id,
            "is_outgoing": false,
            "is_pinned": false,
            "is_from_offline": false,
            "can_be_saved": true,
            "has_timestamped_media": false,
            "is_channel_post": false,
            "is_paid_star_suggested_post": false,
            "is_paid_ton_suggested_post": false,
            "contains_unread_mention": false,
            "date": 1_759_190_400,
            "edit_date": 0,
            "unread_reactions": [],
            "self_destruct_in": 0.0,
            "auto_delete_in": 0.0,
            "via_bot_user_id": 0,
            "sender_business_bot_user_id": 0,
            "sender_boost_count": 0,
            "paid_message_star_count": 0,
            "author_signature": "",
            "media_album_id": "0",
            "effect_id": "0",
            "summary_language_code": "",
            "content": {
                "@type": "messageText",
                "text": {"@type": "formattedText", "text": "hi", "entities": []}
            }
        })
    }

    const CHAT: i64 = -1_001_666_847_309;

    #[test]
    fn a_new_message_rings_new_message() {
        let u = update(json!({
            "@type": "updateNewMessage",
            "message": tdlib_message(CHAT, 89_508_544_512_i64),
        }));
        assert_eq!(
            StreamEvent::from_update(&u),
            Some(StreamEvent::NewMessage {
                chat_id: CHAT,
                message_id: 89_508_544_512,
            })
        );
    }

    /// TDLib sends `updateMessageContent` when a poll's results change
    /// (`PollManager::notify_on_poll_update`): new votes ring like an edit, and
    /// the consumer reads the message again for them.
    #[test]
    fn new_votes_on_a_poll_ring_message_edited() {
        let u = update(json!({
            "@type": "updateMessageContent",
            "chat_id": CHAT,
            "message_id": 43_i64 << 20,
            "new_content": {
                "@type": "messagePoll",
                "poll": {
                    "@type": "poll",
                    "id": "7",
                    "question": {"@type": "formattedText", "text": "Lunch?", "entities": []},
                    "options": [
                        {"@type": "pollOption", "voter_count": 3, "vote_percentage": 75,
                         "is_chosen": false, "is_being_chosen": false,
                         "text": {"@type": "formattedText", "text": "Pasta", "entities": []}},
                        {"@type": "pollOption", "voter_count": 1, "vote_percentage": 25,
                         "is_chosen": false, "is_being_chosen": false,
                         "text": {"@type": "formattedText", "text": "Salad", "entities": []}}
                    ],
                    "total_voter_count": 4,
                    "recent_voter_ids": [],
                    "is_anonymous": true,
                    "type": {"@type": "pollTypeRegular", "allow_multiple_answers": false},
                    "open_period": 0,
                    "close_date": 0,
                    "is_closed": false
                }
            },
        }));
        assert_eq!(
            StreamEvent::from_update(&u),
            Some(StreamEvent::MessageEdited {
                chat_id: CHAT,
                message_id: 43 << 20,
            })
        );
    }

    #[test]
    fn a_content_change_rings_message_edited() {
        let u = update(json!({
            "@type": "updateMessageContent",
            "chat_id": CHAT,
            "message_id": 42_i64 << 20,
            "new_content": {
                "@type": "messageText",
                "text": {"@type": "formattedText", "text": "edited", "entities": []}
            },
        }));
        assert_eq!(
            StreamEvent::from_update(&u),
            Some(StreamEvent::MessageEdited {
                chat_id: CHAT,
                message_id: 42 << 20,
            })
        );
    }

    #[test]
    fn an_edit_rings_message_edited() {
        let u = update(json!({
            "@type": "updateMessageEdited",
            "chat_id": CHAT,
            "message_id": 43_i64 << 20,
            "edit_date": 1_759_190_500,
        }));
        assert_eq!(
            StreamEvent::from_update(&u),
            Some(StreamEvent::MessageEdited {
                chat_id: CHAT,
                message_id: 43 << 20,
            })
        );
    }

    fn delete(is_permanent: bool, from_cache: bool) -> Update {
        update(json!({
            "@type": "updateDeleteMessages",
            "chat_id": CHAT,
            "message_ids": [1_i64 << 20, 2_i64 << 20],
            "is_permanent": is_permanent,
            "from_cache": from_cache,
        }))
    }

    #[test]
    fn a_permanent_deletion_rings_messages_deleted() {
        assert_eq!(
            StreamEvent::from_update(&delete(true, false)),
            Some(StreamEvent::MessagesDeleted {
                chat_id: CHAT,
                message_ids: vec![1 << 20, 2 << 20],
            })
        );
    }

    #[test]
    fn a_deletion_that_is_not_permanent_or_only_from_the_cache_is_silent() {
        // A message that merely became inaccessible, or that TDLib only evicted
        // from its cache, still exists: reporting it would tell a consumer to
        // mark live messages deleted.
        assert_eq!(StreamEvent::from_update(&delete(false, false)), None);
        assert_eq!(StreamEvent::from_update(&delete(true, true)), None);
        assert_eq!(StreamEvent::from_update(&delete(false, true)), None);
    }

    #[test]
    fn a_last_message_change_rings_chat_last_message() {
        let u = update(json!({
            "@type": "updateChatLastMessage",
            "chat_id": CHAT,
            "last_message": tdlib_message(CHAT, 99_i64 << 20),
            "positions": [],
        }));
        assert_eq!(
            StreamEvent::from_update(&u),
            Some(StreamEvent::ChatLastMessage {
                chat_id: CHAT,
                message_id: Some(99 << 20),
            })
        );
    }

    #[test]
    fn an_unknown_last_message_rings_chat_last_message_with_no_id() {
        // TDLib: while the last message is unknown, new messages can arrive
        // without an updateNewMessage — so this one must still ring.
        let u = update(json!({
            "@type": "updateChatLastMessage",
            "chat_id": CHAT,
            "positions": [],
        }));
        assert_eq!(
            StreamEvent::from_update(&u),
            Some(StreamEvent::ChatLastMessage {
                chat_id: CHAT,
                message_id: None,
            })
        );
    }

    #[test]
    fn a_reaction_change_rings_message_reactions() {
        // updateMessageInteractionInfo as TDLib sends it when someone reacts:
        // the edit date does not move, so no other frame rings for it.
        let u = update(json!({
            "@type": "updateMessageInteractionInfo",
            "chat_id": CHAT,
            "message_id": 44_i64 << 20,
            "interaction_info": {
                "@type": "messageInteractionInfo",
                "view_count": 0,
                "forward_count": 0,
                "reactions": {
                    "@type": "messageReactions",
                    "reactions": [{
                        "@type": "messageReaction",
                        "type": {"@type": "reactionTypeEmoji", "emoji": "👍"},
                        "total_count": 1,
                        "is_chosen": false,
                        "recent_sender_ids": [{"@type": "messageSenderUser", "user_id": 7}],
                    }],
                    "are_tags": false,
                    "paid_reactors": [],
                    "can_get_added_reactions": true,
                },
            },
        }));
        assert_eq!(
            StreamEvent::from_update(&u),
            Some(StreamEvent::MessageReactions {
                chat_id: CHAT,
                message_id: 44 << 20,
            })
        );
    }

    #[test]
    fn the_last_reaction_taken_back_rings_message_reactions() {
        // With nothing left to report TDLib sends no interaction_info at all.
        // That is the one sign a consumer gets that the reaction is gone, so
        // the frame cannot depend on the info being there.
        let u = update(json!({
            "@type": "updateMessageInteractionInfo",
            "chat_id": CHAT,
            "message_id": 44_i64 << 20,
        }));
        assert_eq!(
            StreamEvent::from_update(&u),
            Some(StreamEvent::MessageReactions {
                chat_id: CHAT,
                message_id: 44 << 20,
            })
        );
    }

    /// A fictional user.
    const OLGA: i64 = 555_000_111;

    #[test]
    fn a_users_update_rings_user_profile_with_the_profile_itself() {
        let u = Update::User(tdlib_rs::types::UpdateUser {
            user: tdlib_user(
                OLGA,
                "Olga",
                "Marsh",
                Some(&["olga_marsh", "olga_m"]),
                "15555550147",
            ),
        });
        assert_eq!(
            StreamEvent::from_update(&u),
            Some(StreamEvent::UserProfile(UserProfile {
                id: OLGA,
                first_name: "Olga".to_string(),
                last_name: "Marsh".to_string(),
                usernames: vec!["olga_marsh".to_string(), "olga_m".to_string()],
                phone_number: Some("15555550147".to_string()),
            }))
        );
    }

    #[test]
    fn a_user_tdlib_knows_nothing_of_rings_nothing() {
        // `get_update_unknown_user_object` (td/telegram/UserManager.cpp): the
        // id alone, names empty, no usernames. Rung as a profile it would
        // wipe the one a consumer holds.
        let mut user = tdlib_user(OLGA, "", "", None, "");
        user.r#type = tdlib_rs::enums::UserType::Unknown;
        let u = Update::User(tdlib_rs::types::UpdateUser { user });
        assert_eq!(StreamEvent::from_update(&u), None);
    }

    #[test]
    fn a_deleted_account_rings_with_its_names_gone() {
        // Telegram keeps nothing of a deleted account but its id: the profile
        // a consumer holds follows it.
        let mut user = tdlib_user(OLGA, "", "", None, "");
        user.r#type = tdlib_rs::enums::UserType::Deleted;
        let u = Update::User(tdlib_rs::types::UpdateUser { user });
        assert_eq!(
            StreamEvent::from_update(&u),
            Some(StreamEvent::UserProfile(UserProfile {
                id: OLGA,
                first_name: String::new(),
                last_name: String::new(),
                usernames: vec![],
                phone_number: None,
            }))
        );
    }

    #[test]
    fn the_user_profile_frame_is_the_shape_user_answers() {
        // One parser for both: the event's data is byte for byte what the
        // `user` command answers for the same TDLib user.
        let user = tdlib_user(OLGA, "Olga", "", None, "");
        let event = StreamEvent::from_update(&Update::User(tdlib_rs::types::UpdateUser {
            user: user.clone(),
        }))
        .unwrap();
        assert_eq!(
            frame(&event),
            json!({"event": "user_profile", "data": serde_json::to_value(UserProfile::from_user(&user)).unwrap()})
        );
        // And without a phone Telegram shares, the key is absent, not empty.
        assert_eq!(
            frame(&event),
            json!({"event": "user_profile", "data": {"id": OLGA, "first_name": "Olga", "last_name": "", "usernames": []}})
        );
    }

    #[test]
    fn unrelated_updates_ring_nothing() {
        for u in [
            json!({"@type": "updateConnectionState", "state": {"@type": "connectionStateReady"}}),
            json!({"@type": "updateChatTitle", "chat_id": CHAT, "title": "x"}),
            // Online and offline: the profile has not changed.
            json!({
                "@type": "updateUserStatus",
                "user_id": OLGA,
                "status": {"@type": "userStatusOnline", "expires": 1_759_190_600},
            }),
            json!({
                "@type": "updateChatReadInbox",
                "chat_id": CHAT,
                "last_read_inbox_message_id": 1_i64 << 20,
                "unread_count": 0,
            }),
            // Reactions ring through updateMessageInteractionInfo. This one only
            // says which of them the account has not seen yet.
            json!({
                "@type": "updateMessageUnreadReactions",
                "chat_id": CHAT,
                "message_id": 44_i64 << 20,
                "unread_reactions": [],
                "unread_reaction_count": 0,
            }),
        ] {
            assert_eq!(StreamEvent::from_update(&update(u.clone())), None, "{u}");
        }
    }

    /// The exact bytes a subscriber reads, parsed back so key order does not
    /// matter but every key and value does.
    fn frame(event: &StreamEvent) -> serde_json::Value {
        let line = event.to_line().unwrap();
        assert!(line.ends_with('\n'), "a frame is one line: {line:?}");
        assert_eq!(
            line.matches('\n').count(),
            1,
            "a frame is one line: {line:?}"
        );
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn event_frames_have_the_documented_shapes() {
        assert_eq!(
            frame(&StreamEvent::NewMessage {
                chat_id: CHAT,
                message_id: 5 << 20,
            }),
            json!({"event": "new_message", "data": {"chat_id": CHAT, "message_id": 5_i64 << 20}})
        );
        assert_eq!(
            frame(&StreamEvent::MessageEdited {
                chat_id: CHAT,
                message_id: 5 << 20,
            }),
            json!({"event": "message_edited", "data": {"chat_id": CHAT, "message_id": 5_i64 << 20}})
        );
        assert_eq!(
            frame(&StreamEvent::MessagesDeleted {
                chat_id: CHAT,
                message_ids: vec![1 << 20, 2 << 20],
            }),
            json!({"event": "messages_deleted", "data": {"chat_id": CHAT, "message_ids": [1_i64 << 20, 2_i64 << 20]}})
        );
        assert_eq!(
            frame(&StreamEvent::ChatLastMessage {
                chat_id: CHAT,
                message_id: Some(5 << 20),
            }),
            json!({"event": "chat_last_message", "data": {"chat_id": CHAT, "message_id": 5_i64 << 20}})
        );
        assert_eq!(
            frame(&StreamEvent::MessageReactions {
                chat_id: CHAT,
                message_id: 5 << 20,
            }),
            json!({"event": "message_reactions", "data": {"chat_id": CHAT, "message_id": 5_i64 << 20}})
        );
        assert_eq!(
            frame(&StreamEvent::UserProfile(UserProfile {
                id: OLGA,
                first_name: "Olga".to_string(),
                last_name: "Marsh".to_string(),
                usernames: vec!["olga_marsh".to_string()],
                phone_number: Some("15555550147".to_string()),
            })),
            json!({"event": "user_profile", "data": {
                "id": OLGA,
                "first_name": "Olga",
                "last_name": "Marsh",
                "usernames": ["olga_marsh"],
                "phone_number": "15555550147",
            }})
        );
        assert_eq!(
            frame(&StreamEvent::Lagged { skipped: 17 }),
            json!({"event": "lagged", "data": {"skipped": 17}})
        );
        assert_eq!(
            frame(&StreamEvent::Heartbeat {}),
            json!({"event": "heartbeat", "data": {}})
        );
    }

    #[test]
    fn an_unknown_last_message_is_an_explicit_null() {
        // `message_id: null` is part of the contract, not an absent key: a
        // consumer reads `data.message_id` on every chat_last_message.
        let line = StreamEvent::ChatLastMessage {
            chat_id: 1,
            message_id: None,
        }
        .to_line()
        .unwrap();
        assert_eq!(
            line,
            "{\"event\":\"chat_last_message\",\"data\":{\"chat_id\":1,\"message_id\":null}}\n"
        );
    }

    #[test]
    fn the_subscribe_ack_has_the_documented_shape() {
        assert_eq!(
            serde_json::to_string(&subscribe_ack(json!("1"))).unwrap(),
            r#"{"id":"1","ok":true,"result":{"subscribed":true}}"#
        );
    }

    #[tokio::test]
    async fn dispatch_refuses_subscribe_it_cannot_serve() {
        // `subscribe` turns a connection into a stream, which only the
        // connection loop can do. Reaching the dispatcher means a caller
        // bypassed that loop, and "unknown command" would be a lie.
        let client = MockClient::default();
        let res = dispatch(&client, req("s", "subscribe", json!({}))).await;
        assert!(!res.ok);
        let err = res.error.unwrap();
        assert!(!err.contains("unknown command"), "{err}");
        assert!(err.contains("connection"), "{err}");
    }

    #[test]
    fn the_read_socket_takes_the_reads_and_nothing_that_changes_a_chat() {
        for cmd in [
            "whoami",
            "chats",
            "groups",
            "unread",
            "search",
            "messages",
            "message",
            "user",
            "download",
            "sync",
            "subscribe",
        ] {
            assert!(Access::Read.allows(cmd), "{cmd} is a read");
            assert!(Access::Full.allows(cmd), "{cmd}");
        }
        for cmd in [
            "send",
            "react",
            "mark_read",
            "mark_unread",
            "delete_chat",
            "report_chat",
            "block",
            "leave_chat",
            "auth",
            "a_command_added_later",
        ] {
            assert!(!Access::Read.allows(cmd), "{cmd} is not a read");
            assert!(Access::Full.allows(cmd), "{cmd}");
        }
    }

    // Env-var-mutating tests are gathered into one to avoid cross-test races on
    // the shared process environment.
    #[test]
    fn socket_paths_respect_env_variants() {
        let prev = std::env::var_os("TG_SERVE_SOCKET");
        let prev_read = std::env::var_os(READ_SOCKET_ENV);

        // Explicit path
        unsafe { std::env::set_var("TG_SERVE_SOCKET", "/tmp/tg-explicit.sock") };
        assert_eq!(
            socket_path().unwrap(),
            PathBuf::from("/tmp/tg-explicit.sock")
        );

        // Empty means disabled
        unsafe { std::env::set_var("TG_SERVE_SOCKET", "") };
        assert!(socket_path().is_none());

        // The read socket: verbatim, and none when unset or empty
        unsafe { std::env::set_var(READ_SOCKET_ENV, "/tmp/tg-read.sock") };
        assert_eq!(
            read_socket_path().unwrap(),
            PathBuf::from("/tmp/tg-read.sock")
        );
        unsafe { std::env::set_var(READ_SOCKET_ENV, "") };
        assert!(read_socket_path().is_none());
        unsafe { std::env::remove_var(READ_SOCKET_ENV) };
        assert!(read_socket_path().is_none());

        // Restore prior state
        match prev {
            Some(v) => unsafe { std::env::set_var("TG_SERVE_SOCKET", v) },
            None => unsafe { std::env::remove_var("TG_SERVE_SOCKET") },
        }
        if let Some(v) = prev_read {
            unsafe { std::env::set_var(READ_SOCKET_ENV, v) };
        }
    }
}
