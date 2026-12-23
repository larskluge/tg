use async_trait::async_trait;
use std::collections::HashSet;
use std::os::raw::c_int;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use tokio::sync::{Mutex, broadcast};

use crate::credentials::tg_data_dir;
use crate::error::{Result, TdLibError, TgError};
use crate::files_limit;
use crate::marks;
use crate::media::{MediaFile, Presentation};
use crate::output::{
    ChatInfo, ContactInfo, DeliveredElement, DownloadReport, DownloadStatus, DownloadedFileResult,
    FailedElement, MediaElements, MessageContentDetails, MessageFileRef, MessageInfo,
    MessageReactionInfo, PartialSendResult, PollOptionInfo, ReactionSender, SendResult, TextMark,
};
use crate::parse_mode::ParseMode;
use crate::reaction_changes::{Answer, Answered, ReactionChange, ReactionChanges};
use crate::reaction_poll;
use crate::reactions::{self, CustomEmoji};
use crate::user_profile::UserProfile;

// Direct FFI to TDLib's synchronous log functions (not exposed by tdlib-rs)
#[link(name = "tdjson")]
unsafe extern "C" {
    fn td_set_log_verbosity_level(new_verbosity_level: c_int);
}

/// Set TDLib's log verbosity level (0 = fatal errors only, 1 = errors, 2 = warnings + errors)
/// Must be called before creating any TDLib client.
fn set_tdlib_log_verbosity(level: i32) {
    unsafe {
        td_set_log_verbosity_level(level);
    }
}

/// Result of looking up a boundary message via `get_boundary_message_id`.
#[derive(Debug, Clone, PartialEq)]
pub enum BoundaryResult {
    /// No boundary — every message in the chat is at or after the cutoff, so
    /// fetch the most recent messages unbounded.
    None,
    /// Stop at this message id (inclusive). The id is one above the newest
    /// message that predates the cutoff, so that message is itself excluded.
    BoundAt(i64),
}

/// What `report_chat` and `leave_chat` read of a chat before they act on it,
/// from TDLib's local state (`getChat`, and `getBasicGroup` or
/// `getSupergroup` for a group's membership).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatStanding {
    pub kind: ChatTypeKind,
    /// The chat shows Telegram's "Report spam" bar (`chatActionBarReportSpam`
    /// or `chatActionBarReportAddBlock`): `reportChat` with no option, no
    /// messages and no text then reports it as spam (`messages.reportSpam`).
    pub can_report_spam: bool,
    /// For a group, the account's status in it is a member's (not left, not
    /// banned). Always `true` for any other chat.
    pub is_member: bool,
}

/// What `reportChat` did with a spam report from the chat's bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpamReport {
    /// Telegram took it (`reportChatResultOk`).
    Reported,
    /// TDLib went to Telegram's report menu instead, the bar having gone in
    /// the meantime, and nothing was reported.
    MenuOffered,
}

/// What TDLib's local state says about whether a chat still exists for this
/// account — the input to deciding that a private chat was deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatPresence {
    /// A one-to-one chat with a user or bot. Only such a chat is ever reported
    /// deleted: leaving a group is a different act with different semantics.
    pub is_private: bool,
    /// `chat.chat_lists` is non-empty: the chat belongs to Main, Archive or a
    /// folder. Deliberately NOT `chat.positions`, which TDLib leaves empty for
    /// a chat that belongs to a list but lies beyond the part of it loaded so
    /// far — every quiet chat, until something loads the whole list.
    pub in_chat_list: bool,
    /// The date of `chat.last_message`, Unix seconds; `None` while TDLib
    /// holds no last message.
    pub last_message_date: Option<i32>,
}

impl ChatPresence {
    /// The state Telegram leaves a private chat in once the account deleted
    /// it: in no chat list, with no last message.
    ///
    /// Necessary, not sufficient. TDLib also shows it, briefly, for a chat it
    /// has just loaded from its database and whose last message it has yet to
    /// load, so `sync` only trusts it after a history read from the end of
    /// the chat came back empty and the state still holds.
    pub fn looks_deleted(&self) -> bool {
        self.is_private && !self.in_chat_list && self.last_message_date.is_none()
    }
}

/// The date to hand `getChatMessageByDate` when looking for the boundary of `cutoff`.
///
/// TDLib returns "the last message sent no later than the specified date", so probing
/// at `cutoff - 1` lands on the newest message *strictly* older than the cutoff.
/// Probing at `cutoff` itself would return a message sent exactly at the cutoff —
/// which `--since-utc` includes, so it must not become an exclusive bound.
///
/// The clamp keeps the probe date non-negative for cutoffs at or before the epoch
/// (`--since-utc 1960-01-01` parses fine). No Telegram message predates the epoch, so
/// probing at 0 finds nothing there either and the lookup correctly reports no bound.
fn boundary_probe_date(cutoff: i32) -> i32 {
    cutoff.saturating_sub(1).max(0)
}

/// Turn the probe result into a fetch boundary.
///
/// `probe_id` is the id of the newest message older than the cutoff, or `None` when
/// TDLib reports 404 (no message predates the cutoff — the whole chat qualifies).
/// Message ids are integers, so `probe_id + 1` is the smallest id that can belong to
/// a message newer than the probe, giving an exclusive bound with an inclusive test.
fn boundary_from_probe(probe_id: Option<i64>) -> BoundaryResult {
    match probe_id {
        Some(id) if id > 0 => BoundaryResult::BoundAt(id + 1),
        _ => BoundaryResult::None,
    }
}

/// Which of the account's chats `chats` and `groups` list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatScope {
    /// The Main list from its top, at most `limit` rows, with no `archived`
    /// on them: what the two have always answered.
    Main { limit: i32 },
    /// Every chat of Main and Archive, each once, Main's first, both lists
    /// loaded whole from TDLib, `archived` on every row. A folder holds only
    /// chats of these two, so this is every chat the account has.
    All,
}

impl ChatScope {
    /// The scope a request's `all` and `limit` ask for: `limit` counts only
    /// without `all`.
    pub fn of(all: bool, limit: i32) -> Self {
        if all { Self::All } else { Self::Main { limit } }
    }
}

#[async_trait]
pub trait TelegramClient: Send + Sync {
    async fn authenticate(&mut self) -> Result<()>;

    async fn is_authenticated(&self) -> bool;

    async fn get_chats(&self, scope: ChatScope) -> Result<Vec<ChatInfo>>;
    async fn get_groups(&self, scope: ChatScope) -> Result<Vec<ChatInfo>>;
    async fn get_unread_chats(&self, limit: i32) -> Result<Vec<ChatInfo>>;

    async fn search_contacts(&self, query: &str) -> Result<Vec<ContactInfo>>;

    async fn find_chat_by_name(&self, name: &str) -> Result<i64>;
    async fn find_chat_by_username(&self, username: &str) -> Result<i64>;
    async fn find_group_by_name(&self, name: &str) -> Result<i64>;

    /// `reply_to`, when set, is a TDLib message id in `chat_id` that this message
    /// is sent as a native reply to. Callers prove it first with
    /// [`TelegramClient::check_reply_target`].
    async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        parse_mode: Option<ParseMode>,
        reply_to: Option<i64>,
    ) -> Result<SendResult>;

    /// Prove `message_id` is a message in `chat_id` that TDLib will let this
    /// account reply to, WITHOUT sending anything.
    ///
    /// It exists because the send cannot be trusted to refuse: given a reply
    /// target it cannot honour, TDLib sends the message anyway, as an ordinary
    /// unthreaded one. So the check is a separate call made before the send, and
    /// its failure is the only way a bad target costs nothing.
    async fn check_reply_target(&self, chat_id: i64, message_id: i64) -> Result<()>;

    /// Send 1-10 already-validated local files as one Telegram message, with
    /// `caption` as the message's caption.
    ///
    /// Deliberately not folded into [`TelegramClient::send_message`]: a media
    /// send returns a *pending* message and uploads afterwards, so its
    /// confirmation semantics differ (see the implementation), and the text
    /// path's behaviour must stay byte-identical for the callers that rely on
    /// it.
    async fn send_media_message(
        &self,
        chat_id: i64,
        caption: &str,
        parse_mode: Option<ParseMode>,
        files: &[MediaFile],
        reply_to: Option<i64>,
    ) -> Result<SendResult>;

    async fn get_messages(
        &self,
        chat_id: i64,
        limit: i32,
        until_message_id: Option<i64>,
    ) -> Result<Vec<MessageInfo>>;

    /// One message by its id, as a listing gives it: from TDLib's cache, or
    /// fetched from Telegram when TDLib does not hold it. Cursors and windows
    /// do not apply. An id that names nothing in `chat_id` is an error.
    async fn get_message(&self, chat_id: i64, message_id: i64) -> Result<MessageInfo>;

    /// Every emoji Telegram offers as a reaction to this message, each in
    /// Telegram's own spelling.
    async fn get_available_reactions(&self, chat_id: i64, message_id: i64) -> Result<Vec<String>>;

    /// React to a message with exactly this emoji: not big, and counted among
    /// the account's recent reactions. Returns once Telegram has answered. Its
    /// refusal is [`TgError::TdLib`] carrying Telegram's own reason. A change
    /// Telegram does not answer in time stays pending
    /// ([`TelegramClient::earlier_reaction_change`]).
    async fn add_message_reaction(&self, chat_id: i64, message_id: i64, emoji: &str) -> Result<()>;

    /// Take back the account's reaction that [`TelegramClient::get_message`]
    /// lists as `emoji`. Refused, and left pending, as
    /// [`TelegramClient::add_message_reaction`] is.
    async fn remove_message_reaction(
        &self,
        chat_id: i64,
        message_id: i64,
        emoji: &str,
    ) -> Result<()>;

    /// The reaction change to this message an earlier request asked for and
    /// Telegram had not answered, with Telegram's answer, waited for at most
    /// [`crate::reaction_changes::REACTION_TIMEOUT_SECS`]. `None` when none is
    /// pending; an error when Telegram still has not answered it.
    async fn earlier_reaction_change(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> Result<Option<Answered>>;

    /// Up to `limit` messages with id > `after_message_id` — the OLDEST ones —
    /// in ascending id order, holding at most `limit` in memory.
    /// `after_message_id <= 0` starts at the chat's first message.
    ///
    /// The forward counterpart of [`TelegramClient::get_messages`], which walks
    /// newest-first and so returns the NEWEST `limit` above its boundary.
    async fn get_messages_after(
        &self,
        chat_id: i64,
        after_message_id: i64,
        limit: i32,
    ) -> Result<Vec<MessageInfo>>;

    /// Find the fetch boundary for `--since-utc` filtering: the lowest message id
    /// that can belong to a message sent at or after `timestamp`.
    async fn get_boundary_message_id(&self, chat_id: i64, timestamp: i32)
    -> Result<BoundaryResult>;

    /// Read [`ChatPresence`] from TDLib's local state (`getChat`, an offline
    /// request). An unknown chat is an error, never a deleted one.
    async fn get_chat_presence(&self, chat_id: i64) -> Result<ChatPresence>;

    /// [`TelegramClient::get_chat_presence`] for a caller to whom an unknown
    /// chat is an answer: `None` for TDLib's 400 "Chat not found". Any other
    /// failure is an error.
    async fn find_chat_presence(&self, chat_id: i64) -> Result<Option<ChatPresence>>;

    /// Delete every message of the chat for this account alone and take the
    /// chat out of every chat list: `deleteChatHistory(remove_from_chat_list:
    /// true, revoke: false)`, what Telegram's "Delete chat" does without "Also
    /// delete for …". TDLib asks Telegram to delete up to the last message it
    /// knows of, so the caller makes sure it knows one first.
    async fn delete_chat_history(&self, chat_id: i64) -> Result<()>;

    /// [`ChatStanding`] from TDLib's local state: `None` for TDLib's 400
    /// "Chat not found". Any other failure is an error.
    async fn find_chat_standing(&self, chat_id: i64) -> Result<Option<ChatStanding>>;

    /// Report the chat as spam from its "Report spam" bar: `reportChat` with
    /// no option, no message ids and no text, answered once Telegram has. The
    /// caller makes sure the bar is there first. Telegram's refusal is
    /// [`TgError::TdLibRefused`].
    async fn report_chat_spam(&self, chat_id: i64) -> Result<SpamReport>;

    /// Put the sender on the account's main block list, or with `blocked:
    /// false` take it off: `setMessageSenderBlockList` with `blockListMain`
    /// or none. A positive id is a user, a negative one a chat. TDLib answers
    /// from its own state and asks Telegram afterwards, keeping the request
    /// until Telegram answers. Its refusal is [`TgError::TdLibRefused`].
    async fn set_message_sender_blocked(&self, sender_id: i64, blocked: bool) -> Result<()>;

    /// Leave a basic group or a supergroup: `leaveChat`, answered once
    /// Telegram has. Its refusal is [`TgError::TdLibRefused`].
    async fn leave_chat(&self, chat_id: i64) -> Result<()>;

    async fn download_message_media(
        &self,
        chat_id: i64,
        message_id: i64,
        options: DownloadOptions,
    ) -> Result<DownloadReport>;

    async fn get_me(&self) -> Result<crate::output::UserInfo>;

    /// One user's profile: `getUser`, offline for an account that is no bot,
    /// bounded by `USER_READ_TIMEOUT_SECS`. TDLib's refusal is
    /// [`TgError::TdLibRefused`]: 400 "User not found" for a user it does not
    /// know ([`is_unknown_user`]).
    async fn get_user(&self, user_id: i64) -> Result<UserProfile>;

    async fn mark_chat_as_read(&self, chat_id: i64) -> Result<()>;
    async fn mark_chat_as_unread(&self, chat_id: i64) -> Result<()>;
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    pub output_dir: PathBuf,
    pub priority: i32,
}

pub struct TdLibClient {
    client_id: Arc<Mutex<Option<i32>>>,
    api_id: i32,
    api_hash: String,
    data_dir: PathBuf,
    authenticated: Arc<Mutex<bool>>,
    tdlib_parameters_sent: Arc<AtomicBool>,
    /// Broadcast sender for TDLib updates from the background receive thread
    update_sender: broadcast::Sender<tdlib_rs::enums::Update>,
    /// Signal to stop the receive loop
    shutdown: Arc<AtomicBool>,
    /// Handle to the receive loop thread
    receive_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    /// Saved from start() for deferred wait_for_sync()
    sync_receiver: Option<broadcast::Receiver<tdlib_rs::enums::Update>>,
    /// How far TDLib's connection had come when start() ended
    connection: tdlib_rs::enums::ConnectionState,
    /// Reaction changes Telegram has not answered yet: TDLib's own copy
    /// already shows them, so a repeat must not be answered from it.
    reaction_changes: Arc<ReactionChanges>,
}

/// Maximum seconds to wait for TDLib to finish syncing updates from the server.
const SYNC_TIMEOUT_SECS: u64 = 5;

/// How many TDLib updates a subscriber of the update channel may fall behind
/// before it loses some (`RecvError::Lagged`). A `tg serve` subscription lives
/// for days and TDLib delivers updates in bursts — a reconnect replays
/// everything missed — so it is sized for the burst, not the steady state. A
/// slot only holds an update while some receiver has yet to read it, and the
/// sender never waits on a slow receiver.
const UPDATE_CHANNEL_CAPACITY: usize = 1024;

/// Maximum seconds to wait for Telegram to confirm a media send. A file is
/// uploaded *after* the send call returns, so this bounds an upload over the
/// caller's link, not a round trip — hence 5 minutes rather than the text
/// path's 10 seconds. Expiry is an error: see `send_media_message`.
const MEDIA_SEND_TIMEOUT_SECS: u64 = 300;

/// Maximum seconds to prove a reply target before a send. The same budget as the
/// text path's own confirmation wait, so a reply send still answers well inside a
/// caller's socket deadline. Expiry refuses the send: see `check_reply_target`.
const REPLY_CHECK_TIMEOUT_SECS: u64 = 10;

/// Maximum seconds to wait for Telegram to confirm deleting a chat. With
/// `delete_chat`'s history read a request is answered within about 30 s, so
/// tg's own words arrive before a caller that gives it 40 s gives up.
const DELETE_CHAT_TIMEOUT_SECS: u64 = 20;

/// Maximum seconds to wait for Telegram to answer a report or a leave. `tg
/// serve` holds its client lock meanwhile, so nothing else is served while
/// Telegram is out of reach.
const CHAT_ACT_TIMEOUT_SECS: u64 = 20;

/// Maximum seconds to read one message by id. TDLib answers from its cache at
/// once, and fetches a message it does not hold over the network: that is the
/// wait this bounds.
const MESSAGE_READ_TIMEOUT_SECS: u64 = 10;

/// Maximum seconds to read one user. `getUser` answers from TDLib's own state,
/// or its database, for any user it has seen; it asks Telegram only for one
/// it knows from a message alone, and this bounds that wait.
const USER_READ_TIMEOUT_SECS: u64 = 10;

/// Maximum seconds to learn which emoji a custom emoji stands for. TDLib
/// answers from its cache once it has seen one and asks Telegram the first
/// time; a listing does not wait longer than this for it.
const CUSTOM_EMOJI_TIMEOUT_SECS: u64 = 5;

/// `getCustomEmojiStickers` takes at most this many ids per call.
const CUSTOM_EMOJI_BATCH: usize = 200;

/// `getMessageAvailableReactions` sorts what it answers into rows for a
/// picker, of 5 to 25 emoji. Every offered emoji is in the answer whatever the
/// width, so this is only a valid one.
const REACTION_ROW_SIZE: i32 = 8;

/// Whether `count` elements go out as an album.
///
/// TDLib's `sendMessageAlbum` carries 2-10 contents and REFUSES a one-element
/// album, so a single file is a plain `sendMessage`. This is also what makes a
/// caller's retry of one remaining file work: a subset of one is not a
/// degenerate album, it is the single-file path.
fn is_album(count: usize) -> bool {
    count > 1
}

/// How far one queued element has got, as far as Telegram has told us.
///
/// Three states, not two, because the actions they call for are opposite:
/// `Delivered` must never be resent, `Failed` is the only class safe to resend,
/// and `Pending` at the end of the wait is neither — TDLib is still uploading,
/// so resending it risks the duplicate and not resending it risks nothing but a
/// human having to look.
#[derive(Debug, Clone, PartialEq)]
enum ElementState {
    Pending,
    Delivered(i64),
    Failed(String),
}

/// Project the per-element states into the wire record, ascending by index.
fn summarise(states: &[ElementState]) -> MediaElements {
    let mut elements = MediaElements::default();
    for (index, state) in states.iter().enumerate() {
        match state {
            ElementState::Delivered(message_id) => elements.delivered.push(DeliveredElement {
                index,
                message_id: *message_id,
            }),
            ElementState::Failed(error) => elements.failed.push(FailedElement {
                index,
                error: error.clone(),
            }),
            ElementState::Pending => elements.unconfirmed.push(index),
        }
    }
    elements
}

/// How an element is named to a human: `files[1] ('chart.png')`.
fn element_label(index: usize, names: &[String]) -> String {
    format!(
        "files[{index}] ('{}')",
        names.get(index).map(String::as_str).unwrap_or_default()
    )
}

/// The ONE error a media send that did not deliver everything fails with.
///
/// `head` says what went wrong; everything after it says what that means for
/// the recipient's chat, and the delivered clause comes first for a reason: an
/// album is N independent messages, so a caller that reads a failure as
/// "nothing arrived" resends the lot and the recipient keeps the delivered
/// files twice — which no later report can undo. The prose is the half a human
/// reads; `TgError::PartialSend`'s payload is the same facts in the form a
/// caller acts on, and both come from the one `states` slice so they cannot
/// disagree.
fn incomplete_send_error(
    head: String,
    states: &[ElementState],
    names: &[String],
    chat_id: i64,
) -> TgError {
    let elements = summarise(states);
    let mut parts = vec![head];

    let clause = |label: &str, which: Vec<String>| format!("{label}: {}", which.join(", "));

    if !elements.delivered.is_empty() {
        let which = elements
            .delivered
            .iter()
            .map(|d| {
                format!(
                    "{} as message {}",
                    element_label(d.index, names),
                    d.message_id
                )
            })
            .collect();
        parts.push(clause("ALREADY DELIVERED, do not resend", which));
    }
    if !elements.failed.is_empty() {
        let which = elements
            .failed
            .iter()
            .map(|f| format!("{}: {}", element_label(f.index, names), f.error))
            .collect();
        parts.push(clause("not delivered, safe to resend", which));
    }
    if !elements.unconfirmed.is_empty() {
        let which = elements
            .unconfirmed
            .iter()
            .map(|i| element_label(*i, names))
            .collect();
        parts.push(clause(
            "still unconfirmed and may yet be delivered — check the chat before resending",
            which,
        ));
    }

    TgError::PartialSend {
        message: parts.join("; "),
        partial: Box::new(PartialSendResult { chat_id, elements }),
    }
}

/// The head of the message for an expired media-send deadline.
fn media_timeout_head(outstanding: usize, total: usize) -> String {
    format!(
        "send: {outstanding} of {total} file(s) were still uploading after {MEDIA_SEND_TIMEOUT_SECS}s"
    )
}

/// The per-element states of an album TDLib only partly accepted: the first
/// `queued` elements are uploading with nothing confirmed either way, and the
/// rest carry `reason`, having never been queued at all.
fn partly_queued_states(queued: usize, total: usize, reason: &str) -> Vec<ElementState> {
    (0..total)
        .map(|i| {
            if i < queued {
                ElementState::Pending
            } else {
                ElementState::Failed(reason.to_string())
            }
        })
        .collect()
}

/// What a TDLib update says about one queued message.
///
/// Extracted from the update so the wait loop below can be exercised without
/// TDLib: `types::Message` has no constructor a test can reasonably build, and
/// the part worth testing is the loop's bookkeeping, not the field access.
#[derive(Debug, Clone, PartialEq)]
enum SendOutcome {
    Succeeded {
        old_message_id: i64,
        message_id: i64,
        chat_id: i64,
        /// The message the SERVER-accepted copy replies to, if any. Read from the
        /// confirmation, not the pending copy, because a reply TDLib queued can be
        /// dropped by the time the upload lands.
        reply_to: Option<i64>,
    },
    Failed {
        old_message_id: i64,
        error: String,
    },
}

/// Read a send confirmation out of a TDLib update, or `None` for the updates
/// that say nothing about a send.
fn send_outcome(update: tdlib_rs::enums::Update) -> Option<SendOutcome> {
    use tdlib_rs::enums::Update;
    match update {
        Update::MessageSendSucceeded(u) => Some(SendOutcome::Succeeded {
            old_message_id: u.old_message_id,
            message_id: u.message.id,
            chat_id: u.message.chat_id,
            reply_to: reply_in_chat(u.message.chat_id, u.message.reply_to.as_ref()),
        }),
        Update::MessageSendFailed(u) => Some(SendOutcome::Failed {
            old_message_id: u.old_message_id,
            error: u.error.message,
        }),
        _ => None,
    }
}

/// Wait until Telegram has resolved EVERY queued element, then report the whole
/// picture: the first element's real id on a clean send, or an error that still
/// names what was delivered.
///
/// This is the media send's whole contract with its caller, and it differs from
/// the text path on purpose. A local file is uploaded *after* `sendMessage`
/// returns, so the pending message id the call hands back means only "TDLib
/// accepted the job". Returning Ok with that id on a timeout — what the text
/// path does — reports a delivery that may never happen, and a caller that
/// records the id has already filed the send as done. So an Ok here means every
/// element confirmed, never a temporary id.
///
/// **A failure does not return early.** An album is N independent messages with
/// N independent confirmations: the first `MessageSendFailed` says nothing about
/// the elements still uploading, and abandoning the wait there reported a flat
/// failure for a send whose other elements then arrived — so the caller's retry
/// delivered them a second time. The loop therefore keeps waiting until every
/// element is resolved or the deadline expires, and reports all three classes
/// (see [`incomplete_send_error`]).
///
/// `names` is parallel to `pending` and only supplies the filename the prose
/// names.
async fn await_send_confirmations<T: Clone>(
    receiver: &mut broadcast::Receiver<T>,
    classify: impl Fn(T) -> Option<SendOutcome>,
    pending: &[i64],
    names: &[String],
    chat_id: i64,
    timeout: tokio::time::Duration,
) -> Result<SendResult> {
    let total = pending.len();
    let mut states = vec![ElementState::Pending; total];
    let mut outstanding = total;
    let mut result_chat_id = chat_id;
    // Which element's confirmation `result_chat_id` came from. An album's
    // elements share a chat, but the lowest index wins so that a partial whose
    // first element failed still reports the chat Telegram named.
    let mut chat_id_from: Option<usize> = None;
    // What the first element — the one carrying the caption, the one a reader sees
    // as the reply — replies to, as the server accepted it.
    let mut first_reply_to: Option<i64> = None;

    let deadline = tokio::time::Instant::now() + timeout;

    // Both ways the deadline can expire — checked at the top of the loop, and
    // reported by `tokio::time::timeout` — report the same thing.
    let timed_out = |states: &[ElementState], outstanding: usize, chat: i64| {
        incomplete_send_error(media_timeout_head(outstanding, total), states, names, chat)
    };

    while outstanding > 0 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(timed_out(&states, outstanding, result_chat_id));
        }

        let received = match tokio::time::timeout(remaining, receiver.recv()).await {
            Ok(Ok(update)) => update,
            // Updates were dropped because this receiver fell behind; the
            // confirmations being waited on may still be ahead of us. Treating
            // a lag as a closed channel would fail a send about to succeed.
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(e)) => {
                let delivered = states
                    .iter()
                    .filter(|s| matches!(s, ElementState::Delivered(_)))
                    .count();
                return Err(incomplete_send_error(
                    format!(
                        "send: update channel closed after {delivered} of {total} file(s) were confirmed ({e})"
                    ),
                    &states,
                    names,
                    result_chat_id,
                ));
            }
            Err(_) => return Err(timed_out(&states, outstanding, result_chat_id)),
        };

        let Some(outcome) = classify(received) else {
            continue;
        };

        // TDLib announces one terminal outcome per message but is free to
        // re-announce it, so the first resolution of an element wins: counting
        // one twice would underflow `outstanding` and end the wait with
        // elements still in flight.
        let (index, state) = match outcome {
            SendOutcome::Succeeded {
                old_message_id,
                message_id,
                chat_id,
                reply_to,
            } => {
                let Some(i) = pending.iter().position(|id| *id == old_message_id) else {
                    continue;
                };
                if chat_id_from.is_none_or(|seen| i < seen) {
                    result_chat_id = chat_id;
                    chat_id_from = Some(i);
                }
                if i == 0 && states[0] == ElementState::Pending {
                    first_reply_to = reply_to;
                }
                (i, ElementState::Delivered(message_id))
            }
            SendOutcome::Failed {
                old_message_id,
                error,
            } => {
                let Some(i) = pending.iter().position(|id| *id == old_message_id) else {
                    continue;
                };
                (i, ElementState::Failed(error))
            }
        };

        if states[index] == ElementState::Pending {
            states[index] = state;
            outstanding -= 1;
        }
    }

    if states
        .iter()
        .any(|s| matches!(s, ElementState::Failed(_) | ElementState::Pending))
    {
        let failed = states
            .iter()
            .filter(|s| matches!(s, ElementState::Failed(_)))
            .count();
        return Err(incomplete_send_error(
            format!("send: {failed} of {total} file(s) were not delivered"),
            &states,
            names,
            result_chat_id,
        ));
    }

    // The album's first message is the one carrying the caption, so its id is
    // the one a caller records for the send as a whole.
    let Some(ElementState::Delivered(message_id)) = states.first().cloned() else {
        return Err(TgError::Other(
            "send: nothing to confirm; a media send carries at least one file".to_string(),
        ));
    };

    Ok(SendResult {
        message_id,
        chat_id: result_chat_id,
        // Raw: what the accepted first element replies to. The caller, which knows
        // what was ASKED, turns this into a confirmation (`confirmed_reply_to`).
        reply_to_message_id: first_reply_to,
        elements: Some(summarise(&states)),
    })
}

/// How the wait for TDLib's sync ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Synced {
    Done,
    /// Not within the wait. `online`: TDLib had reached Telegram and was still at it; without a
    /// network there is nothing to sync with.
    TimedOut {
        online: bool,
    },
    /// TDLib's updates went by faster than they were read, so the wait could not see its end.
    Interrupted,
}

/// Wait for TDLib's connection to reach `ConnectionState::Ready`, indicating
/// that the server sync (downloading updates received while offline) is complete.
/// Returns immediately if `connection`, its state so far, is already that.
/// Times out after `timeout` duration if Ready never arrives.
async fn wait_for_connection_sync(
    mut receiver: broadcast::Receiver<tdlib_rs::enums::Update>,
    mut connection: tdlib_rs::enums::ConnectionState,
    timeout: std::time::Duration,
) -> Synced {
    use tdlib_rs::enums::{ConnectionState, Update};

    let deadline = tokio::time::Instant::now() + timeout;
    while connection != ConnectionState::Ready {
        match tokio::time::timeout_at(deadline, receiver.recv()).await {
            Ok(Ok(Update::ConnectionState(cs))) => connection = cs.state,
            Ok(Ok(_)) => {}
            Ok(Err(_)) => {
                eprintln!("Warning: TDLib sync interrupted; results may be stale");
                return Synced::Interrupted;
            }
            Err(_) => {
                eprintln!(
                    "Warning: TDLib sync timed out after {}s; results may be stale",
                    timeout.as_secs()
                );
                return Synced::TimedOut {
                    online: connection == ConnectionState::Updating,
                };
            }
        }
    }
    Synced::Done
}

impl TdLibClient {
    /// The reply-target proof itself, without the deadline `check_reply_target`
    /// puts around it.
    async fn check_reply_target_unbounded(&self, chat_id: i64, message_id: i64) -> Result<()> {
        let client_id = self.get_client_id().await?;
        // The send opens a private chat before sending; the check must see the
        // chat the send will, or a DM that is not yet loaded fails here for a
        // reason that has nothing to do with the target.
        let _ = tdlib_rs::functions::create_private_chat(chat_id, true, client_id).await;

        // getMessage first: it is the call that fetches a message TDLib has not
        // cached, and it answers 404 for an id that names nothing in this chat.
        tdlib_rs::functions::get_message(chat_id, message_id, client_id)
            .await
            .map_err(|e| {
                TgError::Other(format!(
                    "send: reply_to message {message_id} is not accessible in chat {chat_id}: {}",
                    e.message
                ))
            })?;
        // TDLib's own precondition for inputMessageReplyToMessage: "a message can
        // be replied in the same chat and forum topic only if
        // messageProperties.can_be_replied".
        let tdlib_rs::enums::MessageProperties::MessageProperties(props) =
            tdlib_rs::functions::get_message_properties(chat_id, message_id, client_id)
                .await
                .map_err(|e| {
                    TgError::Other(format!(
                        "send: could not read whether message {message_id} in chat {chat_id} accepts a reply: {}",
                        e.message
                    ))
                })?;
        if !props.can_be_replied {
            return Err(TgError::Other(format!(
                "send: message {message_id} in chat {chat_id} cannot be replied to"
            )));
        }
        Ok(())
    }

    /// `getMessage`, bounded by [`MESSAGE_READ_TIMEOUT_SECS`].
    async fn tdlib_message(
        &self,
        client_id: i32,
        chat_id: i64,
        message_id: i64,
    ) -> Result<tdlib_rs::types::Message> {
        let timeout = tokio::time::Duration::from_secs(MESSAGE_READ_TIMEOUT_SECS);
        let read = tdlib_rs::functions::get_message(chat_id, message_id, client_id);
        match tokio::time::timeout(timeout, read).await {
            Ok(Ok(message)) => Ok(unwrap_message(message)),
            Ok(Err(e)) => Err(TgError::Other(format!(
                "message {message_id} is not accessible in chat {chat_id}: {}",
                e.message
            ))),
            Err(_) => Err(TgError::Other(format!(
                "message {message_id} in chat {chat_id} could not be read within {MESSAGE_READ_TIMEOUT_SECS}s"
            ))),
        }
    }

    /// TDLib messages as the `MessageInfo`s every listing gives, in order.
    async fn message_infos(
        &self,
        client_id: i32,
        messages: Vec<tdlib_rs::types::Message>,
    ) -> Vec<MessageInfo> {
        let custom = self
            .custom_emoji(
                client_id,
                messages.iter().map(|m| m.interaction_info.as_ref()),
            )
            .await;
        let mut result = Vec::with_capacity(messages.len());
        for msg in messages {
            result.push(self.message_info(client_id, msg, &custom).await);
        }
        result
    }

    /// One TDLib message as a `MessageInfo`. `custom` names the standard emoji
    /// behind the custom emoji its reactions use ([`Self::custom_emoji`]).
    async fn message_info(
        &self,
        client_id: i32,
        msg: tdlib_rs::types::Message,
        custom: &CustomEmoji,
    ) -> MessageInfo {
        let mut extracted = extract_message_data(&msg.content);
        if let Err(e) =
            add_contact_usernames(self, msg.chat_id, msg.id, &mut extracted.content).await
        {
            eprintln!("tg: warning: {e}");
        }
        let (sender_id, sender, sender_is_bot) = match &msg.sender_id {
            tdlib_rs::enums::MessageSender::User(u) => {
                match tdlib_rs::functions::get_user(u.user_id, client_id).await {
                    Ok(ue) => {
                        let user = unwrap_user(ue);
                        let is_bot = user_type_is_bot(&user.r#type);
                        (Some(u.user_id), get_user_full_name(&user), Some(is_bot))
                    }
                    // No user object, no answer. The gap travels as
                    // "Unknown"/`null` rather than as a guessed `false`.
                    Err(_) => (Some(u.user_id), "Unknown".to_string(), None),
                }
            }
            tdlib_rs::enums::MessageSender::Chat(c) => {
                let name = if let Ok(ce) = tdlib_rs::functions::get_chat(c.chat_id, client_id).await
                {
                    unwrap_chat(ce).title
                } else {
                    "Unknown".to_string()
                };
                // A chat sender is a channel or group, not a user account,
                // so it carries no bot marker either way.
                (None, name, Some(false))
            }
        };

        let mut listed = Vec::new();
        for reaction in reactions::listed_reactions(msg.interaction_info.as_ref(), custom) {
            let mut recent_senders = Vec::with_capacity(reaction.senders.len());
            for sender in &reaction.senders {
                recent_senders.push(self.reaction_sender(client_id, sender).await);
            }
            listed.push(MessageReactionInfo {
                emoji: reaction.emoji,
                count: reaction.count,
                chosen: reaction.chosen,
                recent_senders,
            });
        }

        MessageInfo {
            id: msg.id,
            chat_id: msg.chat_id,
            sender_id,
            sender,
            sender_is_bot,
            text: extracted.text,
            marks: extracted.marks,
            date: format_timestamp(msg.date),
            timestamp: msg.date,
            is_outgoing: msg.is_outgoing,
            edit_date: if msg.edit_date == 0 {
                None
            } else {
                Some(format_timestamp(msg.edit_date))
            },
            content_type: extracted.content_type,
            is_downloadable: extracted.is_downloadable,
            download_files: extracted.download_files,
            content: extracted.content,
            reply_to_message_id: reply_in_chat(msg.chat_id, msg.reply_to.as_ref()),
            media_album_id: album_of(msg.media_album_id),
            reactions: listed,
        }
    }

    /// Who reacted, as a message's sender is given: a user by id and display
    /// name, a chat by its title alone. `getUser` and `getChat` answer from
    /// TDLib's memory, and what TDLib does not know there has no name: the
    /// sender is then listed without one.
    async fn reaction_sender(
        &self,
        client_id: i32,
        sender: &tdlib_rs::enums::MessageSender,
    ) -> ReactionSender {
        match sender {
            tdlib_rs::enums::MessageSender::User(u) => ReactionSender {
                id: Some(u.user_id),
                name: tdlib_rs::functions::get_user(u.user_id, client_id)
                    .await
                    .ok()
                    .map(|user| get_user_full_name(&unwrap_user(user)))
                    .filter(|name| !name.is_empty()),
            },
            tdlib_rs::enums::MessageSender::Chat(c) => ReactionSender {
                id: None,
                name: tdlib_rs::functions::get_chat(c.chat_id, client_id)
                    .await
                    .ok()
                    .map(|chat| unwrap_chat(chat).title)
                    .filter(|title| !title.is_empty()),
            },
        }
    }

    /// The standard emoji behind every custom emoji these messages' reactions
    /// use: one `getCustomEmojiStickers` call per [`CUSTOM_EMOJI_BATCH`] of
    /// them, and none when there are none.
    ///
    /// A custom emoji this cannot name is not an error for the listing: the
    /// reaction is left out of it, as the contract says, and the reason goes
    /// to stderr.
    async fn custom_emoji<'a>(
        &self,
        client_id: i32,
        infos: impl Iterator<Item = Option<&'a tdlib_rs::types::MessageInteractionInfo>>,
    ) -> CustomEmoji {
        let mut ids: Vec<i64> = Vec::new();
        for info in infos {
            for id in reactions::custom_emoji_ids(info) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }

        let mut names = CustomEmoji::new();
        let timeout = tokio::time::Duration::from_secs(CUSTOM_EMOJI_TIMEOUT_SECS);
        for batch in ids.chunks(CUSTOM_EMOJI_BATCH) {
            let lookup = tdlib_rs::functions::get_custom_emoji_stickers(batch.to_vec(), client_id);
            match tokio::time::timeout(timeout, lookup).await {
                Ok(Ok(tdlib_rs::enums::Stickers::Stickers(found))) => {
                    names.extend(reactions::custom_emoji_names(&found.stickers));
                }
                Ok(Err(e)) => eprintln!(
                    "tg: could not read what {} custom emoji stand for ({}); reactions with them are left out",
                    batch.len(),
                    e.message
                ),
                Err(_) => eprintln!(
                    "tg: could not read what {} custom emoji stand for within {CUSTOM_EMOJI_TIMEOUT_SECS}s; reactions with them are left out",
                    batch.len()
                ),
            }
        }
        names
    }

    pub fn new(api_id: i32, api_hash: String) -> Result<Self> {
        // Set TDLib log verbosity to fatal errors only (0) before any TDLib operations
        // Level 0 = fatal errors, 1 = errors, 2 = warnings
        set_tdlib_log_verbosity(0);

        let data_dir = tg_data_dir();

        std::fs::create_dir_all(&data_dir)?;

        let (update_sender, _) = broadcast::channel(UPDATE_CHANNEL_CAPACITY);

        Ok(Self {
            client_id: Arc::new(Mutex::new(None)),
            api_id,
            api_hash,
            data_dir,
            authenticated: Arc::new(Mutex::new(false)),
            tdlib_parameters_sent: Arc::new(AtomicBool::new(false)),
            update_sender,
            shutdown: Arc::new(AtomicBool::new(false)),
            receive_handle: Arc::new(Mutex::new(None)),
            sync_receiver: None,
            connection: tdlib_rs::enums::ConnectionState::WaitingForNetwork,
            reaction_changes: Arc::new(ReactionChanges::default()),
        })
    }

    /// The channel every TDLib update is broadcast on — subscribe to it, never
    /// send on it. `tg serve` takes it before the client goes behind its lock,
    /// so a `subscribe` connection reads updates without ever taking the lock.
    /// It is created with the client and never replaced, so a handle taken at
    /// any point stays live for the client's lifetime.
    pub fn updates(&self) -> broadcast::Sender<tdlib_rs::enums::Update> {
        self.update_sender.clone()
    }

    /// Spawn the background receive loop as a native thread.
    /// TDLib's receive() blocks (with 2s timeout), so we use a dedicated thread.
    async fn spawn_receive_loop(&self) {
        let sender = self.update_sender.clone();
        let shutdown = self.shutdown.clone();

        let handle = std::thread::spawn(move || {
            loop {
                // Check shutdown flag
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                // TDLib's receive() has a 2s internal timeout
                if let Some((update, _client_id)) = tdlib_rs::receive() {
                    // Send to all subscribers, ignore errors (no receivers is ok)
                    let _ = sender.send(update);
                }
            }
        });

        *self.receive_handle.lock().await = Some(handle);
    }

    /// Ensure TDLib client and receive loop are initialized.
    async fn ensure_client_initialized(&mut self) -> Result<i32> {
        if let Some(client_id) = *self.client_id.lock().await {
            return Ok(client_id);
        }

        self.shutdown.store(false, Ordering::Relaxed);
        self.tdlib_parameters_sent.store(false, Ordering::Relaxed);

        let client_id = tdlib_rs::create_client();
        *self.client_id.lock().await = Some(client_id);

        // CRITICAL: Spawn receive loop BEFORE any TDLib operations
        self.spawn_receive_loop().await;

        // Small delay to let the receive loop start
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        Ok(client_id)
    }

    async fn set_tdlib_parameters(&self, client_id: i32) -> Result<()> {
        tdlib_rs::functions::set_tdlib_parameters(
            false,
            self.data_dir.join("db").to_string_lossy().to_string(),
            self.data_dir.join("files").to_string_lossy().to_string(),
            String::new(),
            true,
            true,
            true,
            false,
            self.api_id,
            self.api_hash.clone(),
            "en".to_string(),
            "CLI".to_string(),
            "1.0".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
            client_id,
        )
        .await
        .map_err(TgError::from)
    }

    async fn ensure_tdlib_parameters(&self, client_id: i32) -> Result<()> {
        if self.tdlib_parameters_sent.swap(true, Ordering::Relaxed) {
            return Ok(());
        }

        if let Err(err) = self.set_tdlib_parameters(client_id).await {
            self.tdlib_parameters_sent.store(false, Ordering::Relaxed);
            return Err(err);
        }

        Ok(())
    }

    /// Gracefully shut down the TDLib client
    pub async fn shutdown(&mut self) {
        use tdlib_rs::enums::{AuthorizationState, Update};

        // Close TDLib client if started (must happen before stopping receive loop)
        let client_id = *self.client_id.lock().await;
        if let Some(client_id) = client_id {
            // Keep receiving updates until Closed to let TDLib finish teardown.
            let mut receiver = self.update_sender.subscribe();

            // Request TDLib to close with a timeout - don't block forever
            let close_future = tdlib_rs::functions::close(client_id);
            let _ = tokio::time::timeout(tokio::time::Duration::from_secs(2), close_future).await;

            // Wait briefly for authorizationStateClosed before stopping receive loop.
            let wait_for_closed = async {
                loop {
                    match receiver.recv().await {
                        Ok(Update::AuthorizationState(state))
                            if matches!(state.authorization_state, AuthorizationState::Closed) =>
                        {
                            break;
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            };
            let _ =
                tokio::time::timeout(tokio::time::Duration::from_secs(3), wait_for_closed).await;
        }
        *self.client_id.lock().await = None;

        // Signal the receive loop to stop
        self.shutdown.store(true, Ordering::Relaxed);
        *self.authenticated.lock().await = false;
        self.tdlib_parameters_sent.store(false, Ordering::Relaxed);

        // Wait for the receive loop thread to terminate so no TDLib calls outlive shutdown.
        let receive_handle = { self.receive_handle.lock().await.take() };
        if let Some(handle) = receive_handle {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }

    pub async fn start(&mut self) -> Result<()> {
        use tdlib_rs::enums::{AuthorizationState, ConnectionState, Update};

        let client_id = self.ensure_client_initialized().await?;

        // Subscribe to updates before triggering TDLib
        let mut receiver = self.update_sender.subscribe();

        // Trigger TDLib to start sending updates
        let _ = tdlib_rs::functions::get_option("version".to_string(), client_id).await;

        // Wait for authentication to complete
        let mut connection = ConnectionState::WaitingForNetwork;
        loop {
            match receiver.recv().await {
                Ok(update) => {
                    // Track connection state updates that arrive during auth
                    if let Update::ConnectionState(ref cs) = update
                        && connection != ConnectionState::Ready
                    {
                        connection = cs.state.clone();
                    }
                    if let Update::AuthorizationState(state) = update {
                        match state.authorization_state {
                            AuthorizationState::WaitTdlibParameters => {
                                self.ensure_tdlib_parameters(client_id).await?;
                            }
                            AuthorizationState::Ready => {
                                *self.authenticated.lock().await = true;
                                break;
                            }
                            AuthorizationState::WaitPhoneNumber
                            | AuthorizationState::WaitCode(_)
                            | AuthorizationState::WaitPassword(_) => {
                                return Err(TgError::AuthFailed(
                                    "Not authenticated. Run `tg auth` first.".to_string(),
                                ));
                            }
                            AuthorizationState::Closed => {
                                return Err(TgError::AuthFailed("Session closed".to_string()));
                            }
                            _ => {}
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Updates were dropped due to slow consumption during startup;
                    // the auth state update we care about may still arrive.
                    continue;
                }
                Err(e) => {
                    return Err(TgError::Other(format!("Update channel error: {}", e)));
                }
            }
        }

        // Save state for optional wait_for_sync() call
        self.sync_receiver = Some(receiver);
        self.connection = connection;

        Ok(())
    }

    /// Wait for TDLib to finish syncing updates from the server.
    /// After auth, TDLib downloads the "difference" (updates received while offline),
    /// transitioning through ConnectionState: Connecting → Updating → Ready.
    /// Without this wait, getChatHistory may return stale local data because TDLib
    /// hasn't processed the incoming updates yet.
    ///
    /// Only needed before commands that require a fully synced cache (e.g. --since-utc).
    pub async fn wait_for_sync(&mut self) -> Synced {
        let receiver = match self.sync_receiver.take() {
            Some(r) => r,
            None => return Synced::Done,
        };
        wait_for_connection_sync(
            receiver,
            self.connection.clone(),
            tokio::time::Duration::from_secs(SYNC_TIMEOUT_SECS),
        )
        .await
    }

    /// Tell TDLib how much of what it downloads to keep ([`files_limit`]); `None`: everything.
    pub async fn limit_files(&self, max_mib: Option<u32>) -> Result<()> {
        let client_id = self.get_client_id().await?;
        for (name, value) in files_limit::options(max_mib) {
            tdlib_rs::functions::set_option(name.to_string(), Some(value), client_id).await?;
        }
        Ok(())
    }

    async fn get_client_id(&self) -> Result<i32> {
        self.client_id
            .lock()
            .await
            .ok_or_else(|| TgError::Other("Client not started".to_string()))
    }

    async fn collect_chats<F>(&self, scope: ChatScope, filter: F) -> Result<Vec<ChatInfo>>
    where
        F: Fn(&ChatSnapshot) -> bool,
    {
        collect_chats_from_source(self, scope, filter).await
    }
}

/// A chat's kind, from TDLib's chat type ([`chat_type_kind`]). `Other` is a
/// secret chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatTypeKind {
    Private,
    BasicGroup,
    Supergroup,
    Channel,
    Other,
}

/// TDLib has no chat type for a channel: it is a `chatTypeSupergroup` with
/// `is_channel`. Every other supergroup (a forum, a broadcast group) carries
/// the flag as `false` and stays `Supergroup`.
fn chat_type_kind(chat_type: &tdlib_rs::enums::ChatType) -> ChatTypeKind {
    match chat_type {
        tdlib_rs::enums::ChatType::Private(_) => ChatTypeKind::Private,
        tdlib_rs::enums::ChatType::BasicGroup(_) => ChatTypeKind::BasicGroup,
        tdlib_rs::enums::ChatType::Supergroup(s) if s.is_channel => ChatTypeKind::Channel,
        tdlib_rs::enums::ChatType::Supergroup(_) => ChatTypeKind::Supergroup,
        _ => ChatTypeKind::Other,
    }
}

/// What `chats` lists.
fn is_private_chat(chat: &ChatSnapshot) -> bool {
    chat.chat_type == ChatTypeKind::Private
}

/// What `groups` lists. A channel has always been among them, as the
/// supergroup TDLib says it is; `is_channel` on the row tells it from a group.
fn is_group_chat(chat: &ChatSnapshot) -> bool {
    matches!(
        chat.chat_type,
        ChatTypeKind::BasicGroup | ChatTypeKind::Supergroup | ChatTypeKind::Channel
    )
}

#[derive(Clone, Debug)]
struct ChatSnapshot {
    id: i64,
    title: String,
    unread_count: i32,
    last_message: Option<String>,
    chat_type: ChatTypeKind,
    /// Bot marker of the chat's user counterpart; `None` when there is none or
    /// it could not be read.
    is_bot: Option<bool>,
}

impl ChatSnapshot {
    fn to_chat_info(&self) -> ChatInfo {
        ChatInfo {
            id: self.id,
            name: self.title.clone(),
            is_bot: self.is_bot,
            is_channel: self.chat_type == ChatTypeKind::Channel,
            unread_count: self.unread_count,
            last_message: self.last_message.clone(),
            archived: None,
        }
    }
}

/// The two chat lists every chat of the account is in; a folder holds only
/// chats of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatListKind {
    Main,
    Archive,
}

impl ChatListKind {
    /// Both lists, in the order a listing of every chat reads them.
    const BOTH: [Self; 2] = [Self::Main, Self::Archive];

    fn tdlib(self) -> tdlib_rs::enums::ChatList {
        match self {
            Self::Main => tdlib_rs::enums::ChatList::Main,
            Self::Archive => tdlib_rs::enums::ChatList::Archive,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Main => "Main",
            Self::Archive => "Archive",
        }
    }
}

/// How many chats one `loadChats` asks for: TDLib takes at most 100 a call.
const LOAD_CHATS_PAGE: i32 = 100;

/// How many `loadChats` calls a list may take before its load counts as
/// stuck: 100,000 chats, far past any account's.
const MAX_LOAD_CHATS_CALLS: usize = 1000;

#[async_trait]
trait ChatDataSource {
    /// Main's first `limit` chats, as far as TDLib has loaded them.
    async fn fetch_chat_ids(&self, limit: i32) -> Result<Vec<i64>>;
    /// Every chat of `list`, in its order, the list loaded whole first.
    async fn fetch_whole_list(&self, list: ChatListKind) -> Result<Vec<i64>>;
    async fn fetch_chat_snapshot(&self, chat_id: i64) -> Result<ChatSnapshot>;
}

#[async_trait]
impl ChatDataSource for TdLibClient {
    async fn fetch_chat_ids(&self, limit: i32) -> Result<Vec<i64>> {
        let client_id = self.get_client_id().await?;
        let chats_enum = tdlib_rs::functions::get_chats(None, limit, client_id)
            .await
            .map_err(|e| TgError::TdLib(e.message))?;
        Ok(unwrap_chats(chats_enum).chat_ids)
    }

    /// `loadChats` until TDLib answers 404, its word for a list loaded whole
    /// (`Requests.cpp`, `on_request(loadChats)`; `load_dialog_list`), then
    /// `getChats` with no cap, which answers from what is loaded.
    async fn fetch_whole_list(&self, list: ChatListKind) -> Result<Vec<i64>> {
        let client_id = self.get_client_id().await?;
        for _ in 0..MAX_LOAD_CHATS_CALLS {
            match tdlib_rs::functions::load_chats(Some(list.tdlib()), LOAD_CHATS_PAGE, client_id)
                .await
            {
                Ok(()) => continue,
                Err(e) if e.code == 404 => {
                    let chats =
                        tdlib_rs::functions::get_chats(Some(list.tdlib()), i32::MAX, client_id)
                            .await
                            .map_err(|e| TgError::TdLib(e.message))?;
                    return Ok(unwrap_chats(chats).chat_ids);
                }
                Err(e) => {
                    return Err(TgError::TdLib(format!(
                        "loading the {} chat list: {}",
                        list.name(),
                        e.message
                    )));
                }
            }
        }
        Err(TgError::Other(format!(
            "the {} chat list was still not loaded whole after {MAX_LOAD_CHATS_CALLS} loadChats calls",
            list.name()
        )))
    }

    async fn fetch_chat_snapshot(&self, chat_id: i64) -> Result<ChatSnapshot> {
        let client_id = self.get_client_id().await?;
        let chat_enum = tdlib_rs::functions::get_chat(chat_id, client_id)
            .await
            .map_err(|e| TgError::TdLib(e.message))?;
        let chat = unwrap_chat(chat_enum);
        let chat_type = chat_type_kind(&chat.r#type);

        // Only a private chat has a single user counterpart that can carry the
        // bot marker. TDLib answers `getUser` for a listed chat from its local
        // cache, so this costs no server round trip. A failed lookup stays
        // `None` — unknown, not "not a bot".
        let is_bot = match chat.r#type {
            tdlib_rs::enums::ChatType::Private(p) => {
                tdlib_rs::functions::get_user(p.user_id, client_id)
                    .await
                    .ok()
                    .map(|ue| user_type_is_bot(&unwrap_user(ue).r#type))
            }
            _ => None,
        };

        Ok(ChatSnapshot {
            id: chat.id,
            title: chat.title,
            unread_count: chat.unread_count,
            last_message: chat
                .last_message
                .as_ref()
                .and_then(|m| extract_message_text(&m.content)),
            chat_type,
            is_bot,
        })
    }
}

/// What a shared contact's usernames are read from: TDLib's `getUser`.
#[async_trait]
trait UserUsernames: Send + Sync {
    /// The user's `usernames.active_usernames`, in TDLib's order: the ones
    /// `https://t.me/<username>` opens.
    async fn active_usernames(&self, user_id: i64) -> Result<Vec<String>>;
}

#[async_trait]
impl UserUsernames for TdLibClient {
    async fn active_usernames(&self, user_id: i64) -> Result<Vec<String>> {
        Ok(self.get_user(user_id).await?.usernames)
    }
}

/// A shared contact's card with the usernames of the user it names, read now:
/// a card holds none of its own. Any other content, and a card that names no
/// user (`user_id` 0), is left as it is without asking TDLib. A user TDLib does
/// not know leaves the card without usernames, and the error, naming the
/// message but never the card's name or number, is the caller's to log.
async fn add_contact_usernames(
    users: &impl UserUsernames,
    chat_id: i64,
    message_id: i64,
    content: &mut Option<MessageContentDetails>,
) -> Result<()> {
    let Some(MessageContentDetails::Contact {
        user_id, usernames, ..
    }) = content
    else {
        return Ok(());
    };
    if *user_id == 0 {
        return Ok(());
    }
    *usernames = users.active_usernames(*user_id).await.map_err(|e| {
        TgError::Other(format!(
            "message {message_id} in chat {chat_id}: the shared contact's usernames could not be read ({e}); it is listed without them"
        ))
    })?;
    Ok(())
}

/// How many chats of each list the reaction poll asks TDLib for. Both lists together hold far
/// fewer on the account it runs for; TDLib answers from what it has loaded once a list is whole.
const POLL_CHAT_LIMIT: i32 = 2000;

/// Whether a message's content is a live location, ended or not. Viewing one makes TDLib mark
/// its content read whatever the source (`on_message_live_location_viewed`), so the reaction poll
/// never reports one.
fn is_live_location(content: &tdlib_rs::enums::MessageContent) -> bool {
    matches!(content, tdlib_rs::enums::MessageContent::MessageLocation(l) if l.live_period > 0)
}

/// Whether TDLib holds reactions for a message: the ones its own poll re-reads.
fn holds_reactions(info: Option<&tdlib_rs::types::MessageInteractionInfo>) -> bool {
    info.and_then(|i| i.reactions.as_ref())
        .is_some_and(|r| !r.reactions.is_empty())
}

/// What the reaction poll needs of a message.
fn recent_message(message: &tdlib_rs::types::Message) -> reaction_poll::RecentMessage {
    reaction_poll::RecentMessage {
        id: message.id,
        date: i64::from(message.date),
        has_reactions: holds_reactions(message.interaction_info.as_ref()),
        is_live_location: is_live_location(&message.content),
    }
}

/// The `source` and `force_read` the reaction poll reports messages with.
///
/// NEVER `None` or a chat-history source, and never `force_read`: in an open chat the default
/// source is chat history, which marks the messages read. A notification is the source TDLib
/// (1.8.61) does least for: it marks nothing read and asks Telegram only for the messages'
/// reactions (and for a fact check, a paid medium or a story where a message carries one).
fn poll_view_source() -> (Option<tdlib_rs::enums::MessageSource>, bool) {
    (Some(tdlib_rs::enums::MessageSource::Notification), false)
}

/// Whether a chat takes reactions: all of them, or a list that is not empty.
fn reactions_allowed(available: &tdlib_rs::enums::ChatAvailableReactions) -> bool {
    match available {
        tdlib_rs::enums::ChatAvailableReactions::All(_) => true,
        tdlib_rs::enums::ChatAvailableReactions::Some(some) => !some.reactions.is_empty(),
    }
}

#[async_trait]
impl reaction_poll::LocalHistory for TdLibClient {
    async fn local_page(
        &self,
        chat_id: i64,
        from_message_id: i64,
        limit: usize,
    ) -> Result<Vec<reaction_poll::RecentMessage>> {
        let client_id = self.get_client_id().await?;
        let limit = i32::try_from(limit.min(100)).unwrap_or(100);
        // `only_local`: what TDLib holds, from memory or its database; the answer waits on no
        // request (TDLib may preload neighbouring history in the background, as for any read).
        let messages = tdlib_rs::functions::get_chat_history(
            chat_id,
            from_message_id,
            0,
            limit,
            true,
            client_id,
        )
        .await
        .map_err(|e| TgError::TdLib(e.message))?;
        Ok(unwrap_messages(messages)
            .messages
            .iter()
            .flatten()
            .map(recent_message)
            .collect())
    }
}

#[async_trait]
impl reaction_poll::PollSource for TdLibClient {
    async fn poll_chat_ids(&self) -> Result<Vec<i64>> {
        let client_id = self.get_client_id().await?;
        let mut ids = Vec::new();
        for list in ChatListKind::BOTH {
            let chats =
                tdlib_rs::functions::get_chats(Some(list.tdlib()), POLL_CHAT_LIMIT, client_id)
                    .await
                    .map_err(|e| TgError::TdLib(e.message))?;
            ids.extend(unwrap_chats(chats).chat_ids);
        }
        Ok(ids)
    }

    async fn poll_chat_state(&self, chat_id: i64) -> Result<reaction_poll::ChatState> {
        let client_id = self.get_client_id().await?;
        let chat = unwrap_chat(
            tdlib_rs::functions::get_chat(chat_id, client_id)
                .await
                .map_err(|e| TgError::TdLib(e.message))?,
        );
        Ok(reaction_poll::ChatState {
            is_group: matches!(
                chat_type_kind(&chat.r#type),
                ChatTypeKind::BasicGroup | ChatTypeKind::Supergroup
            ),
            reactions_allowed: reactions_allowed(&chat.available_reactions),
            last_message_date: chat.last_message.as_ref().map(|m| i64::from(m.date)),
            read: reaction_poll::ReadState {
                unread_messages: i64::from(chat.unread_count),
                unread_mentions: i64::from(chat.unread_mention_count),
                unread_reactions: i64::from(chat.unread_reaction_count),
                marked_unread: chat.is_marked_as_unread,
                last_read_inbox_message_id: chat.last_read_inbox_message_id,
            },
        })
    }

    async fn local_recent_messages(
        &self,
        chat_id: i64,
        since: i64,
        limit: usize,
    ) -> Result<Vec<reaction_poll::RecentMessage>> {
        reaction_poll::collect_recent(self, chat_id, since, limit).await
    }

    async fn poll_open_chat(&self, chat_id: i64) -> Result<()> {
        let client_id = self.get_client_id().await?;
        tdlib_rs::functions::open_chat(chat_id, client_id)
            .await
            .map_err(|e| TgError::TdLib(e.message))
    }

    async fn report_viewed(&self, chat_id: i64, message_ids: &[i64]) -> Result<()> {
        let client_id = self.get_client_id().await?;
        let (source, force_read) = poll_view_source();
        tdlib_rs::functions::view_messages(
            chat_id,
            message_ids.to_vec(),
            source,
            force_read,
            client_id,
        )
        .await
        .map_err(|e| TgError::TdLib(e.message))
    }

    async fn poll_close_chat(&self, chat_id: i64) -> Result<()> {
        let client_id = self.get_client_id().await?;
        tdlib_rs::functions::close_chat(chat_id, client_id)
            .await
            .map_err(TgError::from)
    }
}

/// The chats of `scope` that `filter` keeps.
async fn collect_chats_from_source<S, F>(
    source: &S,
    scope: ChatScope,
    filter: F,
) -> Result<Vec<ChatInfo>>
where
    S: ChatDataSource,
    F: Fn(&ChatSnapshot) -> bool,
{
    match scope {
        ChatScope::Main { limit } => {
            collect_filtered_chats_from_source(source, limit, filter).await
        }
        ChatScope::All => collect_every_chat_from_source(source, filter).await,
    }
}

/// Every chat of Main and Archive that `filter` keeps, each once: a chat in
/// both lists is Main's. A chat a list names that cannot be read fails the
/// whole listing, since a row left out would read as a chat that is not there.
async fn collect_every_chat_from_source<S, F>(source: &S, filter: F) -> Result<Vec<ChatInfo>>
where
    S: ChatDataSource,
    F: Fn(&ChatSnapshot) -> bool,
{
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for list in ChatListKind::BOTH {
        for chat_id in source.fetch_whole_list(list).await? {
            if !seen.insert(chat_id) {
                continue;
            }
            let chat = source.fetch_chat_snapshot(chat_id).await.map_err(|e| {
                TgError::Other(format!(
                    "chat {chat_id} of the {} list could not be read: {e}",
                    list.name()
                ))
            })?;
            if filter(&chat) {
                let mut row = chat.to_chat_info();
                row.archived = Some(list == ChatListKind::Archive);
                result.push(row);
            }
        }
    }
    Ok(result)
}

async fn collect_filtered_chats_from_source<S, F>(
    source: &S,
    limit: i32,
    filter: F,
) -> Result<Vec<ChatInfo>>
where
    S: ChatDataSource,
    F: Fn(&ChatSnapshot) -> bool,
{
    if limit <= 0 {
        return Ok(Vec::new());
    }

    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut fetch_limit = limit.max(1);
    let mut previous_total = 0usize;

    loop {
        let chat_ids = source.fetch_chat_ids(fetch_limit).await?;
        let total = chat_ids.len();

        for chat_id in chat_ids {
            if !seen.insert(chat_id) {
                continue;
            }

            if let Ok(chat) = source.fetch_chat_snapshot(chat_id).await
                && filter(&chat)
            {
                result.push(chat.to_chat_info());
                if result.len() as i32 >= limit {
                    return Ok(result);
                }
            }
        }

        if total <= previous_total {
            break;
        }

        previous_total = total;

        if total < fetch_limit as usize {
            break;
        }

        let next_limit = fetch_limit.saturating_mul(2);
        if next_limit == fetch_limit {
            break;
        }
        fetch_limit = next_limit;
    }

    Ok(result)
}

/// What a chat's state says of whether it still exists for this account.
fn chat_presence(chat: &tdlib_rs::types::Chat) -> ChatPresence {
    ChatPresence {
        is_private: matches!(chat.r#type, tdlib_rs::enums::ChatType::Private(_)),
        in_chat_list: !chat.chat_lists.is_empty(),
        last_message_date: chat.last_message.as_ref().map(|m| m.date),
    }
}

/// TDLib's error for a chat it does not know: 400 "Chat not found".
fn is_unknown_chat(e: &tdlib_rs::types::Error) -> bool {
    e.code == 400 && e.message == "Chat not found"
}

/// TDLib's error for a message sender it does not know
/// (`get_message_sender_dialog_id`, `td/telegram/MessageSender.cpp`).
pub fn is_unknown_sender(e: &TdLibError) -> bool {
    e.code == 400
        && matches!(
            e.message.as_str(),
            "Unknown user identifier specified" | "Unknown chat identifier specified"
        )
}

/// `getUser`'s error for a user TDLib does not know, or an id that names no
/// user at all (`UserManager::get_user`, `get_input_user`,
/// `td/telegram/UserManager.cpp`).
pub fn is_unknown_user(e: &TdLibError) -> bool {
    e.code == 400
        && matches!(
            e.message.as_str(),
            "User not found" | "Invalid user identifier"
        )
}

/// The account is a member by this status: not left, not banned, and a
/// creator or restricted member who has not left.
fn is_member_status(status: &tdlib_rs::enums::ChatMemberStatus) -> bool {
    use tdlib_rs::enums::ChatMemberStatus;
    match status {
        ChatMemberStatus::Creator(c) => c.is_member,
        ChatMemberStatus::Restricted(r) => r.is_member,
        ChatMemberStatus::Administrator(_) | ChatMemberStatus::Member(_) => true,
        ChatMemberStatus::Left | ChatMemberStatus::Banned(_) => false,
    }
}

/// TDLib's refusal, as the error a caller reads it from.
fn tdlib_refused(e: tdlib_rs::types::Error) -> TgError {
    TgError::TdLibRefused {
        message: e.message.clone(),
        tdlib: e.into(),
    }
}

// Helper to extract Chat fields from the enum
fn unwrap_chat(chat: tdlib_rs::enums::Chat) -> tdlib_rs::types::Chat {
    match chat {
        tdlib_rs::enums::Chat::Chat(c) => c,
    }
}

// Helper to extract User fields from the enum
fn unwrap_user(user: tdlib_rs::enums::User) -> tdlib_rs::types::User {
    match user {
        tdlib_rs::enums::User::User(u) => u,
    }
}

// Helper to extract Message fields from the enum
fn unwrap_message(msg: tdlib_rs::enums::Message) -> tdlib_rs::types::Message {
    match msg {
        tdlib_rs::enums::Message::Message(m) => m,
    }
}

/// The native reply a send carries, or none. Always the same-chat form: a reply
/// target is proved to be in the destination chat before the send, and TDLib's
/// cross-chat form would quote a message the recipient may not be able to see.
fn reply_target(reply_to: Option<i64>) -> Option<tdlib_rs::enums::InputMessageReplyTo> {
    reply_to.map(|message_id| {
        tdlib_rs::enums::InputMessageReplyTo::Message(tdlib_rs::types::InputMessageReplyToMessage {
            message_id,
            quote: None,
            checklist_task_id: 0,
        })
    })
}

/// The reply target TDLib actually attached to a message it accepted, when it is
/// the one asked for. Read back rather than assumed, because TDLib answers a reply
/// it cannot honour by sending the message unthreaded — and a caller told
/// "replied" about that message would be told something false.
fn confirmed_reply(message: &tdlib_rs::types::Message, asked: Option<i64>) -> Option<i64> {
    confirmed_reply_to(message.chat_id, message.reply_to.as_ref(), asked)
}

/// The album a message is a part of: TDLib's `media_album_id`, the same on
/// every part, `0` for a message in none.
fn album_of(media_album_id: i64) -> Option<i64> {
    (media_album_id != 0).then_some(media_album_id)
}

/// The id of the message a message in `chat_id` replies to, when that message is
/// in the same chat. A cross-chat reply (TDLib's `chat_id` names another chat),
/// one into an unknown chat (both ids 0) and a story reply have no target here:
/// a message is keyed on (chat_id, message_id), so another chat's id reported
/// bare would name an unrelated message of this one.
fn reply_in_chat(chat_id: i64, attached: Option<&tdlib_rs::enums::MessageReplyTo>) -> Option<i64> {
    match attached {
        Some(tdlib_rs::enums::MessageReplyTo::Message(r)) if r.chat_id == chat_id => {
            Some(r.message_id)
        }
        _ => None,
    }
}

fn confirmed_reply_to(
    chat_id: i64,
    attached: Option<&tdlib_rs::enums::MessageReplyTo>,
    asked: Option<i64>,
) -> Option<i64> {
    asked.filter(|&id| reply_in_chat(chat_id, attached) == Some(id))
}

// Helper to extract Chats fields from the enum
fn unwrap_chats(chats: tdlib_rs::enums::Chats) -> tdlib_rs::types::Chats {
    match chats {
        tdlib_rs::enums::Chats::Chats(c) => c,
    }
}

// Helper to extract Users fields from the enum
fn unwrap_users(users: tdlib_rs::enums::Users) -> tdlib_rs::types::Users {
    match users {
        tdlib_rs::enums::Users::Users(u) => u,
    }
}

// Helper to extract Messages fields from the enum
fn unwrap_messages(msgs: tdlib_rs::enums::Messages) -> tdlib_rs::types::Messages {
    match msgs {
        tdlib_rs::enums::Messages::Messages(m) => m,
    }
}

// Helper to extract FormattedText fields from the enum
fn unwrap_formatted_text(text: tdlib_rs::enums::FormattedText) -> tdlib_rs::types::FormattedText {
    match text {
        tdlib_rs::enums::FormattedText::FormattedText(t) => t,
    }
}

// Helper to extract File fields from the enum
fn unwrap_file(file: tdlib_rs::enums::File) -> tdlib_rs::types::File {
    match file {
        tdlib_rs::enums::File::File(f) => f,
    }
}

// Telegram Bot API "MarkdownV2" is TDLib markdown parser version 2. Versions 0
// and 1 are the legacy "Markdown" mode with different, laxer syntax — passing
// either would silently parse the body under the wrong rules.
fn tdlib_parse_mode(mode: ParseMode) -> tdlib_rs::enums::TextParseMode {
    match mode {
        ParseMode::Html => tdlib_rs::enums::TextParseMode::Html,
        ParseMode::MarkdownV2 => {
            tdlib_rs::enums::TextParseMode::Markdown(tdlib_rs::types::TextParseModeMarkdown {
                version: 2,
            })
        }
    }
}

/// Build the message content for a send: parse the markup when a parse mode is
/// set, and carry the parsed `FormattedText` — entities and all — straight into
/// `InputMessageText`.
///
/// Split out of `send_message` rather than inlined because this is the only part
/// of the send path a test can reach: `MockClient` records
/// `(chat_id, text, parse_mode)` and never parses, so nothing else can prove
/// that the *parsed* text, not the raw markup, is what reaches TDLib. See
/// `tdlib_parse_tests`.
///
/// `parseTextEntities` is a local TDLib computation (a static request — no
/// Telegram round trip), so calling it before `create_private_chat` leaves zero
/// residue when the markup is bad. TDLib owns the markup rules and computes the
/// UTF-16 entity offsets itself — `tg` never touches offsets and never escapes
/// on the caller's behalf.
async fn build_text_content(
    text: &str,
    parse_mode: Option<ParseMode>,
    client_id: i32,
) -> Result<tdlib_rs::enums::InputMessageContent> {
    use tdlib_rs::enums::InputMessageContent;
    use tdlib_rs::types::InputMessageText;

    let formatted = build_formatted_body(text, parse_mode, client_id).await?;

    Ok(InputMessageContent::InputMessageText(InputMessageText {
        text: formatted,
        link_preview_options: None,
        clear_draft: true,
    }))
}

/// Parse a body under `parse_mode` into TDLib's `FormattedText`.
///
/// Shared by the text send and the media caption deliberately: markup a human
/// approved must behave identically whether it ends up as a message body or as
/// a photo caption, and a second copy of these rules is exactly how the two
/// come to disagree.
async fn build_formatted_body(
    text: &str,
    parse_mode: Option<ParseMode>,
    client_id: i32,
) -> Result<tdlib_rs::types::FormattedText> {
    use tdlib_rs::types::FormattedText;

    let formatted = match parse_mode {
        None => FormattedText {
            text: text.to_string(),
            entities: vec![],
        },
        Some(mode) => {
            let parsed = unwrap_formatted_text(
                tdlib_rs::functions::parse_text_entities(
                    text.to_string(),
                    tdlib_parse_mode(mode),
                    client_id,
                )
                .await
                .map_err(|e| {
                    // Deliberately not `TgError::TdLib`: the send call maps to that
                    // variant too, and a caller (or a human staring at an errored
                    // approval) must be able to tell a permanent markup fault from a
                    // transient send failure. Retrying the identical body can never
                    // succeed, so the message says so.
                    TgError::Other(format!(
                        "parse_mode {}: {} — nothing was sent; the markup must be fixed and re-proposed, retrying the same body will fail identically",
                        mode.as_str(),
                        e.message
                    ))
                })?,
            );

            // Markup-only bodies (`<b></b>`, `**`) parse to the empty string
            // without error. `resolve_message` guarantees a non-empty body, so
            // preserve that invariant here rather than letting TDLib reject an
            // empty message later with an opaque error, after a chat was opened.
            if !text.trim().is_empty() && parsed.text.trim().is_empty() {
                return Err(TgError::Other(format!(
                    "parse_mode {}: message body is empty after parsing markup; nothing was sent",
                    mode.as_str()
                )));
            }

            parsed
        }
    };

    Ok(formatted)
}

/// Build the TDLib contents for a media send: one `InputMessage*` per file, in
/// the caller's order.
///
/// The caption rides on the FIRST content only — Telegram shows one caption per
/// album, and repeating it would either be shown once anyway or, worse, be
/// shown per element depending on the client. `show_caption_above_media` is
/// `false` on every photo because TDLib requires the flag to agree across an
/// album, so it is fixed here rather than exposed.
///
/// `disable_content_type_detection: true` on documents is what makes the
/// caller's `kind` authoritative: without it Telegram may re-read a `.jpg` sent
/// as a file and present it as a photo, changing a payload a human already
/// approved.
///
/// A voice note carries the caller's length and waveform as they are: `tg`
/// neither probes nor transcodes the recording (Ogg Opus, mono, as TDLib
/// documents `inputMessageVoiceNote`), and it is always the one file.
async fn build_media_contents(
    caption: &str,
    parse_mode: Option<ParseMode>,
    files: &[MediaFile],
    client_id: i32,
) -> Result<Vec<tdlib_rs::enums::InputMessageContent>> {
    use tdlib_rs::enums::{InputFile, InputMessageContent};
    use tdlib_rs::types::{
        InputFileLocal, InputMessageDocument, InputMessagePhoto, InputMessageVoiceNote,
    };

    let caption = if caption.trim().is_empty() {
        None
    } else {
        Some(build_formatted_body(caption, parse_mode, client_id).await?)
    };

    Ok(files
        .iter()
        .enumerate()
        .map(|(i, file)| {
            let caption = if i == 0 { caption.clone() } else { None };
            let input = InputFile::Local(InputFileLocal {
                path: file.path.to_string_lossy().into_owned(),
            });
            match &file.presentation {
                Presentation::Photo { width, height } => {
                    InputMessageContent::InputMessagePhoto(InputMessagePhoto {
                        photo: input,
                        thumbnail: None,
                        added_sticker_file_ids: vec![],
                        width: *width,
                        height: *height,
                        caption,
                        show_caption_above_media: false,
                        self_destruct_type: None,
                        has_spoiler: false,
                    })
                }
                Presentation::File => {
                    InputMessageContent::InputMessageDocument(InputMessageDocument {
                        document: input,
                        thumbnail: None,
                        disable_content_type_detection: true,
                        caption,
                    })
                }
                Presentation::Voice(voice) => {
                    InputMessageContent::InputMessageVoiceNote(InputMessageVoiceNote {
                        voice_note: input,
                        duration: voice.duration,
                        waveform: voice.tdlib_waveform(),
                        caption,
                        self_destruct_type: None,
                    })
                }
            }
        })
        .collect())
}

/// Telegram's answer to a TDLib reaction call, as [`ReactionChanges`] keeps
/// it: its reason when it refused.
async fn telegrams_answer(
    call: impl std::future::Future<Output = std::result::Result<(), tdlib_rs::types::Error>>,
) -> Answer {
    call.await.map_err(|e| e.message)
}

fn non_empty(value: &str) -> Option<String> {
    if value.trim().is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn format_duration(seconds: i32) -> String {
    let minutes = seconds / 60;
    let remaining = seconds % 60;
    format!("{minutes}:{remaining:02}")
}

fn media_summary(summary: impl AsRef<str>) -> String {
    format!("[{}]", summary.as_ref())
}

/// A caption in its bracket, `Label: <caption>`, with the marks of its
/// entities placed behind the bracket's opening (`[Label: `). `None` without a
/// caption: whitespace alone is none. The label is written here once, for the
/// text and for the marks' offset.
fn captioned(
    label: &str,
    formatted: &tdlib_rs::types::FormattedText,
    caption: &Option<String>,
) -> Option<(String, Vec<TextMark>)> {
    let caption = caption.as_ref()?;
    let text = format!("{label}: {caption}");
    // `media_summary` puts "[" before the text.
    Some((text, marks::marks(formatted, label.len() + ": ".len() + 1)))
}

fn sticker_format_extension(format: &tdlib_rs::enums::StickerFormat) -> &'static str {
    match format {
        tdlib_rs::enums::StickerFormat::Webp => "webp",
        tdlib_rs::enums::StickerFormat::Tgs => "tgs",
        tdlib_rs::enums::StickerFormat::Webm => "webm",
    }
}

fn sticker_format_name(format: &tdlib_rs::enums::StickerFormat) -> &'static str {
    match format {
        tdlib_rs::enums::StickerFormat::Webp => "webp",
        tdlib_rs::enums::StickerFormat::Tgs => "tgs",
        tdlib_rs::enums::StickerFormat::Webm => "webm",
    }
}

fn best_photo_size(photo: &tdlib_rs::types::Photo) -> Option<&tdlib_rs::types::PhotoSize> {
    photo.sizes.iter().max_by_key(|size| {
        (
            i64::from(size.width) * i64::from(size.height),
            size.photo.size,
            size.photo.expected_size,
        )
    })
}

fn message_file_ref(
    file: &tdlib_rs::types::File,
    is_primary: bool,
    role: Option<&str>,
    file_name: Option<String>,
    mime_type: Option<String>,
) -> MessageFileRef {
    MessageFileRef {
        file_id: file.id,
        is_primary,
        role: role.map(ToOwned::to_owned),
        file_name,
        mime_type,
        size_bytes: file.size,
        expected_size_bytes: file.expected_size,
        local_path: non_empty(&file.local.path),
        remote_id: non_empty(&file.remote.id),
        remote_unique_id: non_empty(&file.remote.unique_id),
        can_be_downloaded: file.local.can_be_downloaded,
        is_downloaded: file.local.is_downloading_completed,
    }
}

#[derive(Debug, Clone)]
struct ExtractedMessageData {
    text: String,
    /// The formatting of `text`, from the entities of its words or caption.
    marks: Vec<TextMark>,
    content_type: Option<String>,
    is_downloadable: bool,
    download_files: Vec<MessageFileRef>,
    content: Option<MessageContentDetails>,
}

/// Extract the TDLib type name from a MessageContent variant using its Debug representation.
/// E.g. `MessagePremiumGiftCode(...)` → `"messagePremiumGiftCode"`, `MessageUnsupported` → `"messageUnsupported"`.
fn tdlib_type_name(content: &tdlib_rs::enums::MessageContent) -> String {
    let debug = format!("{content:?}");
    let variant = debug.split(['(', ' ']).next().unwrap_or(&debug);
    // Convert PascalCase variant name to camelCase TDLib type name (lowercase first char)
    let mut chars = variant.chars();
    match chars.next() {
        Some(c) => c.to_lowercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

/// The one writer of a message's `text` (docs/architecture/messages.md, *A message's `text`*): a
/// content that can carry a caption puts it in the bracket in the measures'
/// place, and says its measures only without one.
fn extract_message_data(content: &tdlib_rs::enums::MessageContent) -> ExtractedMessageData {
    use tdlib_rs::enums::MessageContent;

    match content {
        MessageContent::MessageText(t) => {
            let text = t.text.text.clone();
            ExtractedMessageData {
                marks: marks::marks(&t.text, 0),
                text: if text.is_empty() {
                    "[Text]".to_string()
                } else {
                    text.clone()
                },
                content_type: Some("text".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::Text { text }),
            }
        }
        MessageContent::MessagePhoto(p) => {
            let caption = non_empty(&p.caption.text);
            let best = best_photo_size(&p.photo);
            let mut files = Vec::new();
            let mut width = None;
            let mut height = None;
            if let Some(size) = best {
                width = Some(size.width);
                height = Some(size.height);
                files.push(message_file_ref(
                    &size.photo,
                    true,
                    Some("main"),
                    None,
                    Some("image/jpeg".to_string()),
                ));
            }
            let mut marks = vec![];
            let text = if let Some((text, found)) = captioned("Photo", &p.caption, &caption) {
                marks = found;
                text
            } else if let (Some(w), Some(h)) = (width, height) {
                format!("Photo: {w}x{h}")
            } else {
                "Photo".to_string()
            };
            ExtractedMessageData {
                marks,
                text: media_summary(text),
                content_type: Some("photo".to_string()),
                is_downloadable: !files.is_empty(),
                download_files: files,
                content: Some(MessageContentDetails::Photo {
                    width,
                    height,
                    caption,
                    has_spoiler: p.has_spoiler,
                    is_secret: p.is_secret,
                }),
            }
        }
        MessageContent::MessageVideo(v) => {
            let caption = non_empty(&v.caption.text);
            let mut marks = vec![];
            let text = if let Some((text, found)) = captioned("Video", &v.caption, &caption) {
                marks = found;
                text
            } else {
                format!(
                    "Video: {}x{} {}",
                    v.video.width,
                    v.video.height,
                    format_duration(v.video.duration)
                )
            };
            let files = vec![message_file_ref(
                &v.video.video,
                true,
                Some("main"),
                non_empty(&v.video.file_name),
                non_empty(&v.video.mime_type),
            )];
            ExtractedMessageData {
                marks,
                text: media_summary(text),
                content_type: Some("video".to_string()),
                is_downloadable: true,
                download_files: files,
                content: Some(MessageContentDetails::Video {
                    width: v.video.width,
                    height: v.video.height,
                    duration_seconds: v.video.duration,
                    caption,
                    file_name: non_empty(&v.video.file_name),
                    mime_type: non_empty(&v.video.mime_type),
                    has_spoiler: v.has_spoiler,
                    is_secret: v.is_secret,
                    supports_streaming: v.video.supports_streaming,
                }),
            }
        }
        MessageContent::MessageDocument(d) => {
            let caption = non_empty(&d.caption.text);
            let display_name = non_empty(&d.document.file_name);
            let mut marks = vec![];
            let text = if let Some((text, found)) = captioned("Document", &d.caption, &caption) {
                marks = found;
                text
            } else if let Some(name) = &display_name {
                format!("Document: {name}")
            } else {
                "Document".to_string()
            };
            let files = vec![message_file_ref(
                &d.document.document,
                true,
                Some("main"),
                display_name.clone(),
                non_empty(&d.document.mime_type),
            )];
            ExtractedMessageData {
                marks,
                text: media_summary(text),
                content_type: Some("document".to_string()),
                is_downloadable: true,
                download_files: files,
                content: Some(MessageContentDetails::Document {
                    caption,
                    file_name: display_name,
                    mime_type: non_empty(&d.document.mime_type),
                }),
            }
        }
        MessageContent::MessageSticker(s) => {
            let emoji = non_empty(&s.sticker.emoji);
            let text = if let Some(e) = &emoji {
                format!("Sticker: {e}")
            } else {
                "Sticker".to_string()
            };
            let files = vec![message_file_ref(
                &s.sticker.sticker,
                true,
                Some("main"),
                None,
                None,
            )];
            ExtractedMessageData {
                marks: vec![],
                text: media_summary(text),
                content_type: Some("sticker".to_string()),
                is_downloadable: true,
                download_files: files,
                content: Some(MessageContentDetails::Sticker {
                    emoji,
                    width: s.sticker.width,
                    height: s.sticker.height,
                    format: format!("{:?}", s.sticker.format),
                }),
            }
        }
        MessageContent::MessageAudio(a) => {
            let caption = non_empty(&a.caption.text);
            let title = non_empty(&a.audio.title);
            let performer = non_empty(&a.audio.performer);
            let mut marks = vec![];
            let text = if let Some((text, found)) = captioned("Audio", &a.caption, &caption) {
                marks = found;
                text
            } else {
                let label = title
                    .clone()
                    .or_else(|| non_empty(&a.audio.file_name))
                    .unwrap_or_else(|| "Audio".to_string());
                format!("Audio: {} ({})", label, format_duration(a.audio.duration))
            };
            let files = vec![message_file_ref(
                &a.audio.audio,
                true,
                Some("main"),
                non_empty(&a.audio.file_name),
                non_empty(&a.audio.mime_type),
            )];
            ExtractedMessageData {
                marks,
                text: media_summary(text),
                content_type: Some("audio".to_string()),
                is_downloadable: true,
                download_files: files,
                content: Some(MessageContentDetails::Audio {
                    title,
                    performer,
                    duration_seconds: a.audio.duration,
                    caption,
                    file_name: non_empty(&a.audio.file_name),
                    mime_type: non_empty(&a.audio.mime_type),
                }),
            }
        }
        MessageContent::MessageVoiceNote(v) => {
            let caption = non_empty(&v.caption.text);
            let mut marks = vec![];
            let text = if let Some((text, found)) = captioned("Voice", &v.caption, &caption) {
                marks = found;
                text
            } else {
                format!("Voice: {}", format_duration(v.voice_note.duration))
            };
            let files = vec![message_file_ref(
                &v.voice_note.voice,
                true,
                Some("main"),
                None,
                non_empty(&v.voice_note.mime_type),
            )];
            ExtractedMessageData {
                marks,
                text: media_summary(text),
                content_type: Some("voice".to_string()),
                is_downloadable: true,
                download_files: files,
                content: Some(MessageContentDetails::Voice {
                    duration_seconds: v.voice_note.duration,
                    caption,
                    mime_type: non_empty(&v.voice_note.mime_type),
                    is_listened: v.is_listened,
                }),
            }
        }
        MessageContent::MessageAnimation(a) => {
            let caption = non_empty(&a.caption.text);
            let mut marks = vec![];
            let text = if let Some((text, found)) = captioned("Animation", &a.caption, &caption) {
                marks = found;
                text
            } else {
                format!(
                    "Animation: {}x{} {}",
                    a.animation.width,
                    a.animation.height,
                    format_duration(a.animation.duration)
                )
            };
            let files = vec![message_file_ref(
                &a.animation.animation,
                true,
                Some("main"),
                non_empty(&a.animation.file_name),
                non_empty(&a.animation.mime_type),
            )];
            ExtractedMessageData {
                marks,
                text: media_summary(text),
                content_type: Some("animation".to_string()),
                is_downloadable: true,
                download_files: files,
                content: Some(MessageContentDetails::Animation {
                    width: a.animation.width,
                    height: a.animation.height,
                    duration_seconds: a.animation.duration,
                    caption,
                    file_name: non_empty(&a.animation.file_name),
                    mime_type: non_empty(&a.animation.mime_type),
                    has_spoiler: a.has_spoiler,
                    is_secret: a.is_secret,
                }),
            }
        }
        MessageContent::MessageVideoNote(v) => {
            let text = format!("Video note: {}", format_duration(v.video_note.duration));
            let files = vec![message_file_ref(
                &v.video_note.video,
                true,
                Some("main"),
                None,
                Some("video/mp4".to_string()),
            )];
            ExtractedMessageData {
                marks: vec![],
                text: media_summary(text),
                content_type: Some("video_note".to_string()),
                is_downloadable: true,
                download_files: files,
                content: Some(MessageContentDetails::VideoNote {
                    duration_seconds: v.video_note.duration,
                    length: v.video_note.length,
                    is_viewed: v.is_viewed,
                    is_secret: v.is_secret,
                }),
            }
        }
        MessageContent::MessageLocation(l) => {
            let text = format!(
                "Location: {:.5}, {:.5}",
                l.location.latitude, l.location.longitude
            );
            ExtractedMessageData {
                marks: vec![],
                text: media_summary(text),
                content_type: Some("location".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::Location {
                    latitude: l.location.latitude,
                    longitude: l.location.longitude,
                    horizontal_accuracy: l.location.horizontal_accuracy,
                    live_period: l.live_period,
                    expires_in: l.expires_in,
                    heading: l.heading,
                    proximity_alert_radius: l.proximity_alert_radius,
                }),
            }
        }
        MessageContent::MessageContact(c) => {
            let full_name = if c.contact.last_name.is_empty() {
                c.contact.first_name.clone()
            } else {
                format!("{} {}", c.contact.first_name, c.contact.last_name)
            };
            let text = format!("Contact: {} ({})", full_name, c.contact.phone_number);
            ExtractedMessageData {
                marks: vec![],
                text: media_summary(text),
                content_type: Some("contact".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::Contact {
                    phone_number: c.contact.phone_number.clone(),
                    first_name: c.contact.first_name.clone(),
                    last_name: non_empty(&c.contact.last_name),
                    user_id: c.contact.user_id,
                    vcard: non_empty(&c.contact.vcard),
                    // A card holds no usernames: `message_info` reads them.
                    usernames: vec![],
                }),
            }
        }
        MessageContent::MessageAnimatedEmoji(e) => {
            let mut files = Vec::new();
            let mut custom_emoji_id = None;
            let mut sticker_format = None;
            let mut sticker_width = e.animated_emoji.sticker_width;
            let mut sticker_height = e.animated_emoji.sticker_height;

            if let Some(sticker) = &e.animated_emoji.sticker {
                sticker_width = sticker.width;
                sticker_height = sticker.height;
                let format_name = sticker_format_name(&sticker.format);
                sticker_format = Some(format_name.to_string());
                let ext = sticker_format_extension(&sticker.format);
                files.push(message_file_ref(
                    &sticker.sticker,
                    true,
                    Some("main"),
                    Some(format!("emoji.{ext}")),
                    None,
                ));

                if let tdlib_rs::enums::StickerFullType::CustomEmoji(custom) = &sticker.full_type {
                    custom_emoji_id = Some(custom.custom_emoji_id);
                }
            }

            if let Some(sound) = &e.animated_emoji.sound {
                files.push(message_file_ref(
                    sound,
                    files.is_empty(),
                    Some("sound"),
                    Some("emoji_sound.ogg".to_string()),
                    Some("audio/ogg".to_string()),
                ));
            }

            let emoji = non_empty(&e.emoji);
            let emoji_text = emoji.clone().unwrap_or_else(|| "emoji".to_string());
            let text = media_summary(format!("Emoji: {emoji_text}"));
            ExtractedMessageData {
                marks: vec![],
                text,
                content_type: Some("emoji".to_string()),
                is_downloadable: !files.is_empty(),
                download_files: files,
                content: Some(MessageContentDetails::Emoji {
                    emoji,
                    sticker_width,
                    sticker_height,
                    fitzpatrick_type: e.animated_emoji.fitzpatrick_type,
                    sticker_format,
                    custom_emoji_id,
                    has_sound: e.animated_emoji.sound.is_some(),
                }),
            }
        }
        MessageContent::MessagePoll(p) => {
            let poll_type = match &p.poll.r#type {
                tdlib_rs::enums::PollType::Regular(_) => "regular".to_string(),
                tdlib_rs::enums::PollType::Quiz(_) => "quiz".to_string(),
            };
            let text = format!("Poll: {}", p.poll.question.text);
            ExtractedMessageData {
                marks: vec![],
                text: media_summary(text),
                content_type: Some("poll".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::Poll {
                    question: p.poll.question.text.clone(),
                    option_count: p.poll.options.len(),
                    options: p
                        .poll
                        .options
                        .iter()
                        .map(|option| PollOptionInfo {
                            text: option.text.text.clone(),
                            voter_count: option.voter_count,
                        })
                        .collect(),
                    total_voter_count: p.poll.total_voter_count,
                    is_anonymous: p.poll.is_anonymous,
                    is_closed: p.poll.is_closed,
                    poll_type,
                }),
            }
        }
        MessageContent::MessageCall(c) => {
            let discard_reason = match &c.discard_reason {
                tdlib_rs::enums::CallDiscardReason::Empty => "unknown",
                tdlib_rs::enums::CallDiscardReason::Missed => "missed",
                tdlib_rs::enums::CallDiscardReason::Declined => "declined",
                tdlib_rs::enums::CallDiscardReason::Disconnected => "disconnected",
                tdlib_rs::enums::CallDiscardReason::HungUp => "hung_up",
                _ => "other",
            }
            .to_string();
            let kind = if c.is_video { "Video call" } else { "Call" };
            let text = if c.duration > 0 {
                format!("{kind} ({discard_reason}, {}s)", c.duration)
            } else {
                format!("{kind} ({discard_reason})")
            };
            ExtractedMessageData {
                marks: vec![],
                text,
                content_type: Some("call".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::Call {
                    is_video: c.is_video,
                    discard_reason,
                    duration_seconds: c.duration,
                }),
            }
        }
        MessageContent::MessageContactRegistered => ExtractedMessageData {
            marks: vec![],
            text: "Contact registered".to_string(),
            content_type: Some("contact_registered".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ContactRegistered {}),
        },
        MessageContent::MessageVenue(v) => {
            let text = format!("Venue: {}, {}", v.venue.title, v.venue.address);
            ExtractedMessageData {
                marks: vec![],
                text,
                content_type: Some("venue".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::Venue {
                    title: v.venue.title.clone(),
                    address: v.venue.address.clone(),
                    latitude: v.venue.location.latitude,
                    longitude: v.venue.location.longitude,
                    provider: non_empty(&v.venue.provider),
                }),
            }
        }
        MessageContent::MessagePinMessage(p) => ExtractedMessageData {
            marks: vec![],
            text: "Pinned a message".to_string(),
            content_type: Some("pin_message".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::PinMessage {
                pinned_message_id: p.message_id,
            }),
        },
        MessageContent::MessageGiftedPremium(g) => {
            let text = format!("Gifted Premium ({} months)", g.month_count);
            ExtractedMessageData {
                marks: vec![],
                text,
                content_type: Some("gifted_premium".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::GiftedPremium {
                    gifter_user_id: g.gifter_user_id,
                    currency: g.currency.clone(),
                    amount: g.amount,
                    month_count: g.month_count,
                }),
            }
        }
        MessageContent::MessageDice(d) => {
            let text = format!("Dice: {} (value: {})", d.emoji, d.value);
            ExtractedMessageData {
                marks: vec![],
                text,
                content_type: Some("dice".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::Dice {
                    emoji: d.emoji.clone(),
                    value: d.value,
                }),
            }
        }
        MessageContent::MessageGame(g) => {
            let text = format!("Game: {}", g.game.title);
            ExtractedMessageData {
                marks: vec![],
                text,
                content_type: Some("game".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::Game {
                    title: g.game.title.clone(),
                    short_name: g.game.short_name.clone(),
                    description: g.game.description.clone(),
                }),
            }
        }
        MessageContent::MessageStory(s) => {
            let text = format!("Story from chat {}", s.story_poster_chat_id);
            ExtractedMessageData {
                marks: vec![],
                text,
                content_type: Some("story".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::Story {
                    story_poster_chat_id: s.story_poster_chat_id,
                    story_id: s.story_id,
                    via_mention: s.via_mention,
                }),
            }
        }
        MessageContent::MessageInvoice(inv) => {
            let text = format!(
                "Invoice: {} ({} {})",
                inv.product_info.title, inv.total_amount, inv.currency
            );
            ExtractedMessageData {
                marks: vec![],
                text,
                content_type: Some("invoice".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::Invoice {
                    title: inv.product_info.title.clone(),
                    currency: inv.currency.clone(),
                    total_amount: inv.total_amount,
                    is_test: inv.is_test,
                }),
            }
        }
        MessageContent::MessageVideoChatScheduled(v) => ExtractedMessageData {
            marks: vec![],
            text: format!("Video chat scheduled (start: {})", v.start_date),
            content_type: Some("video_chat_scheduled".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::VideoChatScheduled {
                group_call_id: v.group_call_id,
                start_date: v.start_date,
            }),
        },
        MessageContent::MessageVideoChatStarted(v) => ExtractedMessageData {
            marks: vec![],
            text: "Video chat started".to_string(),
            content_type: Some("video_chat_started".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::VideoChatStarted {
                group_call_id: v.group_call_id,
            }),
        },
        MessageContent::MessageVideoChatEnded(v) => ExtractedMessageData {
            marks: vec![],
            text: format!("Video chat ended ({}s)", v.duration),
            content_type: Some("video_chat_ended".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::VideoChatEnded {
                duration_seconds: v.duration,
            }),
        },
        MessageContent::MessageInviteVideoChatParticipants(v) => ExtractedMessageData {
            marks: vec![],
            text: format!("Invited {} participants to video chat", v.user_ids.len()),
            content_type: Some("invite_video_chat_participants".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::InviteVideoChatParticipants {
                group_call_id: v.group_call_id,
                user_ids: v.user_ids.clone(),
            }),
        },
        MessageContent::MessageBasicGroupChatCreate(g) => ExtractedMessageData {
            marks: vec![],
            text: format!("Group created: {}", g.title),
            content_type: Some("group_created".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::BasicGroupChatCreate {
                title: g.title.clone(),
                member_user_ids: g.member_user_ids.clone(),
            }),
        },
        MessageContent::MessageSupergroupChatCreate(g) => ExtractedMessageData {
            marks: vec![],
            text: format!("Supergroup created: {}", g.title),
            content_type: Some("supergroup_created".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::SupergroupChatCreate {
                title: g.title.clone(),
            }),
        },
        MessageContent::MessageChatChangeTitle(t) => ExtractedMessageData {
            marks: vec![],
            text: format!("Chat title changed to: {}", t.title),
            content_type: Some("chat_change_title".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatChangeTitle {
                title: t.title.clone(),
            }),
        },
        MessageContent::MessageChatChangePhoto(_) => ExtractedMessageData {
            marks: vec![],
            text: "Chat photo changed".to_string(),
            content_type: Some("chat_change_photo".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatChangePhoto {}),
        },
        MessageContent::MessageChatDeletePhoto => ExtractedMessageData {
            marks: vec![],
            text: "Chat photo deleted".to_string(),
            content_type: Some("chat_delete_photo".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatDeletePhoto {}),
        },
        MessageContent::MessageChatAddMembers(m) => ExtractedMessageData {
            marks: vec![],
            text: format!("Members added: {:?}", m.member_user_ids),
            content_type: Some("members_added".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatAddMembers {
                member_user_ids: m.member_user_ids.clone(),
            }),
        },
        MessageContent::MessageChatJoinByLink => ExtractedMessageData {
            marks: vec![],
            text: "Joined by invite link".to_string(),
            content_type: Some("chat_join_by_link".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatJoinByLink {}),
        },
        MessageContent::MessageChatJoinByRequest => ExtractedMessageData {
            marks: vec![],
            text: "Joined by request".to_string(),
            content_type: Some("chat_join_by_request".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatJoinByRequest {}),
        },
        MessageContent::MessageChatDeleteMember(m) => ExtractedMessageData {
            marks: vec![],
            text: format!("Member removed: {}", m.user_id),
            content_type: Some("chat_delete_member".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatDeleteMember { user_id: m.user_id }),
        },
        MessageContent::MessageChatUpgradeTo(u) => ExtractedMessageData {
            marks: vec![],
            text: format!("Upgraded to supergroup {}", u.supergroup_id),
            content_type: Some("chat_upgrade_to".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatUpgradeTo {
                supergroup_id: u.supergroup_id,
            }),
        },
        MessageContent::MessageChatUpgradeFrom(u) => ExtractedMessageData {
            marks: vec![],
            text: format!("Upgraded from basic group: {}", u.title),
            content_type: Some("chat_upgrade_from".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatUpgradeFrom {
                title: u.title.clone(),
                basic_group_id: u.basic_group_id,
            }),
        },
        MessageContent::MessageScreenshotTaken => ExtractedMessageData {
            marks: vec![],
            text: "Screenshot taken".to_string(),
            content_type: Some("screenshot_taken".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ScreenshotTaken {}),
        },
        MessageContent::MessageChatSetBackground(b) => ExtractedMessageData {
            marks: vec![],
            text: "Chat background changed".to_string(),
            content_type: Some("chat_set_background".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatSetBackground {
                old_background_message_id: b.old_background_message_id,
                only_for_self: b.only_for_self,
            }),
        },
        MessageContent::MessageChatSetTheme(t) => ExtractedMessageData {
            marks: vec![],
            text: match &t.theme {
                Some(_) => format!("Chat theme set to: {:?}", t.theme),
                None => "Chat theme reset".to_string(),
            },
            content_type: Some("chat_set_theme".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatSetTheme {
                theme: t.theme.as_ref().map(|th| format!("{th:?}")),
            }),
        },
        MessageContent::MessageChatSetMessageAutoDeleteTime(t) => ExtractedMessageData {
            marks: vec![],
            text: if t.message_auto_delete_time == 0 {
                "Auto-delete timer disabled".to_string()
            } else {
                format!("Auto-delete timer set to {}s", t.message_auto_delete_time)
            },
            content_type: Some("chat_set_message_auto_delete_time".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatSetMessageAutoDeleteTime {
                message_auto_delete_time: t.message_auto_delete_time,
                from_user_id: t.from_user_id,
            }),
        },
        MessageContent::MessageChatBoost(b) => ExtractedMessageData {
            marks: vec![],
            text: format!("Chat boosted ({} boosts)", b.boost_count),
            content_type: Some("chat_boost".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatBoost {
                boost_count: b.boost_count,
            }),
        },
        MessageContent::MessageForumTopicCreated(t) => ExtractedMessageData {
            marks: vec![],
            text: format!("Forum topic created: {}", t.name),
            content_type: Some("forum_topic_created".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ForumTopicCreated {
                name: t.name.clone(),
            }),
        },
        MessageContent::MessageForumTopicEdited(t) => ExtractedMessageData {
            marks: vec![],
            text: if t.name.is_empty() {
                "Forum topic edited".to_string()
            } else {
                format!("Forum topic renamed to: {}", t.name)
            },
            content_type: Some("forum_topic_edited".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ForumTopicEdited {
                name: t.name.clone(),
                edit_icon_custom_emoji_id: t.edit_icon_custom_emoji_id,
                icon_custom_emoji_id: t.icon_custom_emoji_id,
            }),
        },
        MessageContent::MessageForumTopicIsClosedToggled(t) => ExtractedMessageData {
            marks: vec![],
            text: if t.is_closed {
                "Forum topic closed".to_string()
            } else {
                "Forum topic reopened".to_string()
            },
            content_type: Some("forum_topic_is_closed_toggled".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ForumTopicIsClosedToggled {
                is_closed: t.is_closed,
            }),
        },
        MessageContent::MessageForumTopicIsHiddenToggled(t) => ExtractedMessageData {
            marks: vec![],
            text: if t.is_hidden {
                "Forum topic hidden".to_string()
            } else {
                "Forum topic unhidden".to_string()
            },
            content_type: Some("forum_topic_is_hidden_toggled".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ForumTopicIsHiddenToggled {
                is_hidden: t.is_hidden,
            }),
        },
        MessageContent::MessageSuggestProfilePhoto(_) => ExtractedMessageData {
            marks: vec![],
            text: "Profile photo suggested".to_string(),
            content_type: Some("suggest_profile_photo".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::SuggestProfilePhoto {}),
        },
        MessageContent::MessageCustomServiceAction(a) => ExtractedMessageData {
            marks: vec![],
            text: a.text.clone(),
            content_type: Some("custom_service_action".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::CustomServiceAction {
                text: a.text.clone(),
            }),
        },
        MessageContent::MessageGameScore(g) => ExtractedMessageData {
            marks: vec![],
            text: format!("Game score: {}", g.score),
            content_type: Some("game_score".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::GameScore {
                game_message_id: g.game_message_id,
                game_id: g.game_id,
                score: g.score,
            }),
        },
        MessageContent::MessagePaymentSuccessful(p) => ExtractedMessageData {
            marks: vec![],
            text: format!("Payment: {} {}", p.total_amount, p.currency),
            content_type: Some("payment_successful".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::PaymentSuccessful {
                invoice_chat_id: p.invoice_chat_id,
                invoice_message_id: p.invoice_message_id,
                currency: p.currency.clone(),
                total_amount: p.total_amount,
                is_recurring: p.is_recurring,
                invoice_name: non_empty(&p.invoice_name),
            }),
        },
        MessageContent::MessagePremiumGiftCode(g) => ExtractedMessageData {
            marks: vec![],
            text: format!("Premium gift code ({} months)", g.month_count),
            content_type: Some("premium_gift_code".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::PremiumGiftCode {
                is_from_giveaway: g.is_from_giveaway,
                is_unclaimed: g.is_unclaimed,
                currency: g.currency.clone(),
                amount: g.amount,
                month_count: g.month_count,
                code: g.code.clone(),
            }),
        },
        MessageContent::MessageGiveawayCreated(_) => ExtractedMessageData {
            marks: vec![],
            text: "Premium giveaway created".to_string(),
            content_type: Some("premium_giveaway_created".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::GiveawayCreated {}),
        },
        MessageContent::MessageGiveaway(g) => ExtractedMessageData {
            marks: vec![],
            text: format!("Premium giveaway ({} winners)", g.winner_count),
            content_type: Some("premium_giveaway".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::Giveaway {
                winner_count: g.winner_count,
            }),
        },
        MessageContent::MessageGiveawayCompleted(g) => ExtractedMessageData {
            marks: vec![],
            text: format!("Premium giveaway completed ({} winners)", g.winner_count),
            content_type: Some("premium_giveaway_completed".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::GiveawayCompleted {
                giveaway_message_id: g.giveaway_message_id,
                winner_count: g.winner_count,
                unclaimed_prize_count: g.unclaimed_prize_count,
            }),
        },
        MessageContent::MessageGiveawayWinners(g) => ExtractedMessageData {
            marks: vec![],
            text: format!("Premium giveaway winners ({} winners)", g.winner_count),
            content_type: Some("premium_giveaway_winners".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::GiveawayWinners {
                boosted_chat_id: g.boosted_chat_id,
                giveaway_message_id: g.giveaway_message_id,
                winner_count: g.winner_count,
                winner_user_ids: g.winner_user_ids.clone(),
                unclaimed_prize_count: g.unclaimed_prize_count,
            }),
        },
        MessageContent::MessageUsersShared(u) => ExtractedMessageData {
            marks: vec![],
            text: format!("Users shared ({} users)", u.users.len()),
            content_type: Some("users_shared".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::UsersShared {
                button_id: u.button_id,
            }),
        },
        MessageContent::MessageChatShared(c) => ExtractedMessageData {
            marks: vec![],
            text: "Chat shared".to_string(),
            content_type: Some("chat_shared".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatShared {
                button_id: c.button_id,
            }),
        },
        MessageContent::MessageBotWriteAccessAllowed(_) => ExtractedMessageData {
            marks: vec![],
            text: "Bot write access allowed".to_string(),
            content_type: Some("bot_write_access_allowed".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::BotWriteAccessAllowed {}),
        },
        MessageContent::MessageWebAppDataSent(w) => ExtractedMessageData {
            marks: vec![],
            text: format!("Web app data sent: {}", w.button_text),
            content_type: Some("web_app_data_sent".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::WebAppDataSent {
                button_text: w.button_text.clone(),
            }),
        },
        MessageContent::MessagePassportDataSent(_) => ExtractedMessageData {
            marks: vec![],
            text: "Passport data sent".to_string(),
            content_type: Some("passport_data_sent".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::PassportDataSent {}),
        },
        MessageContent::MessageProximityAlertTriggered(p) => ExtractedMessageData {
            marks: vec![],
            text: format!("Proximity alert ({}m)", p.distance),
            content_type: Some("proximity_alert_triggered".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ProximityAlertTriggered {
                distance: p.distance,
            }),
        },
        MessageContent::MessageExpiredPhoto => ExtractedMessageData {
            marks: vec![],
            text: "Expired photo".to_string(),
            content_type: Some("expired_photo".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ExpiredPhoto {}),
        },
        MessageContent::MessageExpiredVideo => ExtractedMessageData {
            marks: vec![],
            text: "Expired video".to_string(),
            content_type: Some("expired_video".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ExpiredVideo {}),
        },
        MessageContent::MessageExpiredVideoNote => ExtractedMessageData {
            marks: vec![],
            text: "Expired video note".to_string(),
            content_type: Some("expired_video_note".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ExpiredVideoNote {}),
        },
        MessageContent::MessageExpiredVoiceNote => ExtractedMessageData {
            marks: vec![],
            text: "Expired voice note".to_string(),
            content_type: Some("expired_voice_note".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ExpiredVoiceNote {}),
        },
        MessageContent::MessageGroupCall(g) => {
            let kind = if g.is_video {
                "Video call"
            } else {
                "Group call"
            };
            let text = if g.duration > 0 {
                format!("{kind} ({} sec)", g.duration)
            } else if g.was_missed {
                format!("{kind} (missed)")
            } else {
                kind.to_string()
            };
            ExtractedMessageData {
                marks: vec![],
                text,
                content_type: Some("group_call".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::GroupCall {
                    is_video: g.is_video,
                    duration: g.duration,
                }),
            }
        }
        MessageContent::MessageGiftedStars(g) => ExtractedMessageData {
            marks: vec![],
            text: format!("Gifted {} stars", g.star_count),
            content_type: Some("gifted_stars".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::GiftedStars {
                gifter_user_id: g.gifter_user_id,
                receiver_user_id: g.receiver_user_id,
                star_count: g.star_count,
            }),
        },
        MessageContent::MessagePaidMedia(p) => {
            // Its measure is its price: the media stay hidden until bought.
            let caption = non_empty(&p.caption.text);
            let mut marks = vec![];
            let text = if let Some((text, found)) = captioned("Paid media", &p.caption, &caption) {
                marks = found;
                text
            } else {
                format!("Paid media: {} stars", p.star_count)
            };
            ExtractedMessageData {
                marks,
                text: media_summary(text),
                content_type: Some("paid_media".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::PaidMedia {
                    star_count: p.star_count,
                    caption,
                }),
            }
        }
        MessageContent::MessageGift(_) => ExtractedMessageData {
            marks: vec![],
            text: "Gift".to_string(),
            content_type: Some("gift".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::Gift {}),
        },
        MessageContent::MessageGiveawayPrizeStars(g) => ExtractedMessageData {
            marks: vec![],
            text: format!("Giveaway prize: {} stars", g.star_count),
            content_type: Some("giveaway_prize_stars".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::GiveawayPrizeStars {
                star_count: g.star_count,
                giveaway_message_id: g.giveaway_message_id,
            }),
        },
        MessageContent::MessageChatOwnerChanged(o) => ExtractedMessageData {
            marks: vec![],
            text: format!("Chat owner changed to user {}", o.new_owner_user_id),
            content_type: Some("chat_owner_changed".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatOwnerChanged {
                new_owner_user_id: o.new_owner_user_id,
            }),
        },
        MessageContent::MessageChatOwnerLeft(o) => ExtractedMessageData {
            marks: vec![],
            text: "Chat owner left".to_string(),
            content_type: Some("chat_owner_left".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::ChatOwnerLeft {
                new_owner_user_id: o.new_owner_user_id,
            }),
        },
        MessageContent::MessagePaymentRefunded(r) => ExtractedMessageData {
            marks: vec![],
            text: format!("Payment refunded ({} {})", r.total_amount, r.currency),
            content_type: Some("payment_refunded".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: Some(MessageContentDetails::PaymentRefunded {
                currency: r.currency.clone(),
                total_amount: r.total_amount,
            }),
        },
        MessageContent::MessageUnsupported => {
            let tdlib_type = "messageUnsupported".to_string();
            ExtractedMessageData {
                marks: vec![],
                text: "[Unsupported]".to_string(),
                content_type: Some("unsupported".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::Unsupported { tdlib_type }),
            }
        }
        other => {
            let tdlib_type = tdlib_type_name(other);
            ExtractedMessageData {
                marks: vec![],
                text: format!("[{}]", tdlib_type),
                content_type: Some("unsupported".to_string()),
                is_downloadable: false,
                download_files: vec![],
                content: Some(MessageContentDetails::Unsupported { tdlib_type }),
            }
        }
    }
}

#[async_trait]
trait MessageHistorySource: Send + Sync {
    /// One TDLib `getChatHistory` call: the window of `chat_id`'s history
    /// anchored at `from_message_id` (0 = latest). `offset` is 0 for "at or
    /// older than the anchor", or `-k` (1..=99) to additionally include the `k`
    /// messages just newer than it; `limit` must then be at least `k`.
    /// Returns messages newest-first. May return fewer than `limit`.
    async fn fetch_batch(
        &self,
        chat_id: i64,
        from_message_id: i64,
        offset: i32,
        limit: i32,
    ) -> Result<Vec<MessageInfo>>;
}

/// How many empty `getChatHistory` answers a walker tolerates before deciding
/// there is nothing to fetch. TDLib answers empty while it is still loading a
/// window from its database or the server, so one empty answer is not "no
/// messages".
const MAX_EMPTY_HISTORY_ATTEMPTS: u32 = 5;

/// Pause between retries of an empty `getChatHistory` answer.
const EMPTY_HISTORY_RETRY_MS: u64 = 300;

async fn collect_messages_paginated<S: MessageHistorySource>(
    source: &S,
    chat_id: i64,
    limit: i32,
    until_message_id: Option<i64>,
) -> Result<Vec<MessageInfo>> {
    let mut result = Vec::new();
    let mut from_message_id: i64 = 0;
    let mut seen_ids = std::collections::HashSet::new();
    let mut empty_attempts = 0;

    while result.len() < limit as usize {
        let remaining = (limit - result.len() as i32).min(100);

        let msgs: Vec<_> = source
            .fetch_batch(chat_id, from_message_id, 0, remaining)
            .await?
            .into_iter()
            .filter(|m| seen_ids.insert(m.id))
            .collect();

        if msgs.is_empty() {
            empty_attempts += 1;
            if empty_attempts >= MAX_EMPTY_HISTORY_ATTEMPTS {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(EMPTY_HISTORY_RETRY_MS)).await;
            continue;
        }

        empty_attempts = 0;
        from_message_id = msgs.last().unwrap().id;

        let mut hit_boundary = false;
        for msg in msgs {
            if let Some(boundary_id) = until_message_id
                && msg.id < boundary_id
            {
                // msg is older than the boundary — stop without including it
                hit_boundary = true;
                break;
            }
            let msg_id = msg.id;
            result.push(msg);
            if let Some(boundary_id) = until_message_id
                && msg_id == boundary_id
            {
                // msg is exactly at the boundary — include it, then stop
                hit_boundary = true;
                break;
            }
            if result.len() >= limit as usize {
                break;
            }
        }

        if hit_boundary {
            break;
        }
    }

    Ok(result)
}

/// The most messages newer than its anchor one `getChatHistory` call can be
/// asked for: TDLib requires `offset` in `-99..=0` and `limit <= 100`.
const MAX_FORWARD_OFFSET: i32 = 99;

/// Where a forward walk from the very beginning of a chat anchors: the
/// smallest server message id (`ServerMessageId(1) << 20`). No message in a
/// chat's server history is older, so every message is "newer" than it, and it
/// is a valid server id, which TDLib turns into `messages.getHistory` with
/// `offset_id = 1` — Telegram's own idiom for reading history from the start.
/// `0` cannot be used: to `getChatHistory` it means "from the last message".
const FIRST_SERVER_MESSAGE_ID: i64 = 1 << 20;

/// Collect up to `limit` messages of `chat_id` with id > `after_message_id`,
/// the OLDEST ones, in ascending id order. `after_message_id <= 0` starts at
/// the chat's first message.
///
/// Memory is bounded by `limit` plus one TDLib window: the walk steps forward
/// from its cursor and never loads the rest of the gap, unlike
/// `tg messages --oldest-first`, which reads the whole window and then reverses
/// it (and OOM-killed a 512M sidecar at ~140k messages).
///
/// Each call is `getChatHistory(from = cursor, offset = -99, limit = 100)`:
/// "the messages just newer than the cursor", newest-first. TDLib builds that
/// window from its contiguous local history (its iterator stops at a gap and
/// loads the missing part instead), so the newer messages in an answer are the
/// ones immediately after the cursor, and advancing the cursor to the newest
/// of them never skips a message. How many come back is TDLib's choice: an
/// answer anchored on an existing message spends one step on it, and any
/// answer may be shorter than asked. Neither matters, because the walk keeps
/// going until it has `limit` messages or runs out.
///
/// Two ways to run out, deliberately told apart:
/// - an EMPTY answer means TDLib is still loading (or the chat has no
///   messages): retry, as the newest-first walker does;
/// - a non-empty answer with nothing newer than the cursor means TDLib
///   answered from the cursor itself and found nothing after it — the chat's
///   newest message is reached. Stop at once, with no retry: that is every
///   idle chat on every sync tick.
///
/// Stopping early is never lossy here: the caller's cursor only advances past
/// messages it was given, so anything not returned now is returned next time.
async fn collect_messages_forward<S: MessageHistorySource>(
    source: &S,
    chat_id: i64,
    after_message_id: i64,
    limit: i32,
) -> Result<Vec<MessageInfo>> {
    let limit = limit.max(0) as usize;
    let mut result: Vec<MessageInfo> = Vec::with_capacity(limit);
    let mut cursor = after_message_id.max(0);
    let mut empty_attempts = 0;

    while result.len() < limit {
        let from_message_id = if cursor > 0 {
            cursor
        } else {
            FIRST_SERVER_MESSAGE_ID
        };
        let batch = source
            .fetch_batch(
                chat_id,
                from_message_id,
                -MAX_FORWARD_OFFSET,
                MAX_FORWARD_OFFSET + 1,
            )
            .await?;

        if batch.is_empty() {
            empty_attempts += 1;
            if empty_attempts >= MAX_EMPTY_HISTORY_ATTEMPTS {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(EMPTY_HISTORY_RETRY_MS)).await;
            continue;
        }
        empty_attempts = 0;

        let mut newer: Vec<MessageInfo> = batch.into_iter().filter(|m| m.id > cursor).collect();
        if newer.is_empty() {
            break;
        }
        newer.sort_unstable_by_key(|m| m.id);
        newer.truncate(limit - result.len());
        cursor = newer.last().map_or(cursor, |m| m.id);
        result.extend(newer);
    }

    Ok(result)
}

fn get_user_full_name(user: &tdlib_rs::types::User) -> String {
    if user.last_name.is_empty() {
        user.first_name.clone()
    } else {
        format!("{} {}", user.first_name, user.last_name)
    }
}

/// Telegram's own bot marker. `userTypeBot` is the only authoritative signal —
/// a display name is not one (a person may be surnamed "Talbot"). A deleted
/// bot reports `userTypeDeleted`, which is indistinguishable from a deleted
/// person, so it reads as not-a-bot.
fn user_type_is_bot(user_type: &tdlib_rs::enums::UserType) -> bool {
    matches!(user_type, tdlib_rs::enums::UserType::Bot(_))
}

#[async_trait]
impl MessageHistorySource for TdLibClient {
    async fn fetch_batch(
        &self,
        chat_id: i64,
        from_message_id: i64,
        offset: i32,
        limit: i32,
    ) -> Result<Vec<MessageInfo>> {
        let client_id = self.get_client_id().await?;

        let msgs_enum = tdlib_rs::functions::get_chat_history(
            chat_id,
            from_message_id,
            offset,
            limit,
            false,
            client_id,
        )
        .await
        .map_err(|e| {
            let msg = e.message.to_lowercase();
            if msg.contains("not found")
                || msg.contains("private")
                || msg.contains("kicked")
                || msg.contains("banned")
                || msg.contains("restricted")
                || msg.contains("deleted")
                || msg.contains("deactivated")
            {
                TgError::ChatInaccessible(chat_id)
            } else {
                TgError::TdLib(e.message)
            }
        })?;

        let messages = unwrap_messages(msgs_enum)
            .messages
            .into_iter()
            .flatten()
            .collect();
        Ok(self.message_infos(client_id, messages).await)
    }
}

#[async_trait]
impl TelegramClient for TdLibClient {
    async fn authenticate(&mut self) -> Result<()> {
        use std::io::{self, BufRead, Write};
        use tdlib_rs::enums::AuthorizationState;

        let phone = std::env::var("TG_PHONE").ok();

        let client_id = self.ensure_client_initialized().await?;

        // Subscribe to updates from the background receive loop
        let mut receiver = self.update_sender.subscribe();

        // TDLib needs at least one request before it sends updates.
        // Send a simple request to trigger the update flow.
        let _ = tdlib_rs::functions::get_option("version".to_string(), client_id).await;

        // Handle current state immediately to avoid hanging when already authorized.
        if let Ok(state) = tdlib_rs::functions::get_authorization_state(client_id).await {
            match state {
                AuthorizationState::WaitTdlibParameters => {
                    self.ensure_tdlib_parameters(client_id).await?;
                }
                AuthorizationState::WaitPhoneNumber => {
                    let phone_number = match &phone {
                        Some(p) => p.clone(),
                        None => {
                            print!("Enter phone number (E.164 format, e.g. +1234567890): ");
                            io::stdout().flush().ok();
                            io::stdin()
                                .lock()
                                .lines()
                                .next()
                                .ok_or_else(|| {
                                    TgError::Other("Failed to read phone number".to_string())
                                })?
                                .map_err(|e| TgError::Other(e.to_string()))?
                                .trim()
                                .to_string()
                        }
                    };
                    println!("Sending phone number...");
                    tdlib_rs::functions::set_authentication_phone_number(
                        phone_number,
                        None,
                        client_id,
                    )
                    .await
                    .map_err(|e| TgError::AuthFailed(e.message))?;
                }
                AuthorizationState::WaitCode(_) => {
                    println!("A verification code was sent to your Telegram app.");
                    print!("Enter the code from Telegram: ");
                    io::stdout().flush().ok();
                    let code = io::stdin()
                        .lock()
                        .lines()
                        .next()
                        .ok_or_else(|| TgError::Other("Failed to read code".to_string()))?
                        .map_err(|e| TgError::Other(e.to_string()))?;
                    tdlib_rs::functions::check_authentication_code(code, client_id)
                        .await
                        .map_err(|e| TgError::AuthFailed(e.message))?;
                }
                AuthorizationState::WaitPassword(_) => {
                    print!("Enter 2FA password: ");
                    io::stdout().flush().ok();
                    let password = io::stdin()
                        .lock()
                        .lines()
                        .next()
                        .ok_or_else(|| TgError::Other("Failed to read password".to_string()))?
                        .map_err(|e| TgError::Other(e.to_string()))?;
                    tdlib_rs::functions::check_authentication_password(password, client_id)
                        .await
                        .map_err(|e| TgError::AuthFailed(e.message))?;
                }
                AuthorizationState::Ready => {
                    *self.authenticated.lock().await = true;
                    return Ok(());
                }
                AuthorizationState::Closed => {
                    return Err(TgError::AuthFailed("Session closed".to_string()));
                }
                _ => {}
            }
        }

        loop {
            match receiver.recv().await {
                Ok(update) => {
                    if let tdlib_rs::enums::Update::AuthorizationState(state) = update {
                        match state.authorization_state {
                            AuthorizationState::WaitTdlibParameters => {
                                self.ensure_tdlib_parameters(client_id).await?;
                            }
                            AuthorizationState::WaitPhoneNumber => {
                                let phone_number = match &phone {
                                    Some(p) => p.clone(),
                                    None => {
                                        print!(
                                            "Enter phone number (E.164 format, e.g. +1234567890): "
                                        );
                                        io::stdout().flush().ok();
                                        io::stdin()
                                            .lock()
                                            .lines()
                                            .next()
                                            .ok_or_else(|| {
                                                TgError::Other(
                                                    "Failed to read phone number".to_string(),
                                                )
                                            })?
                                            .map_err(|e| TgError::Other(e.to_string()))?
                                            .trim()
                                            .to_string()
                                    }
                                };
                                println!("Sending phone number...");
                                tdlib_rs::functions::set_authentication_phone_number(
                                    phone_number,
                                    None,
                                    client_id,
                                )
                                .await
                                .map_err(|e| TgError::AuthFailed(e.message))?;
                            }
                            AuthorizationState::WaitCode(_) => {
                                println!("A verification code was sent to your Telegram app.");
                                print!("Enter the code from Telegram: ");
                                io::stdout().flush().ok();
                                let code = io::stdin()
                                    .lock()
                                    .lines()
                                    .next()
                                    .ok_or_else(|| {
                                        TgError::Other("Failed to read code".to_string())
                                    })?
                                    .map_err(|e| TgError::Other(e.to_string()))?;
                                tdlib_rs::functions::check_authentication_code(code, client_id)
                                    .await
                                    .map_err(|e| TgError::AuthFailed(e.message))?;
                            }
                            AuthorizationState::WaitPassword(_) => {
                                print!("Enter 2FA password: ");
                                io::stdout().flush().ok();
                                let password = io::stdin()
                                    .lock()
                                    .lines()
                                    .next()
                                    .ok_or_else(|| {
                                        TgError::Other("Failed to read password".to_string())
                                    })?
                                    .map_err(|e| TgError::Other(e.to_string()))?;
                                tdlib_rs::functions::check_authentication_password(
                                    password, client_id,
                                )
                                .await
                                .map_err(|e| TgError::AuthFailed(e.message))?;
                            }
                            AuthorizationState::Ready => {
                                *self.authenticated.lock().await = true;
                                return Ok(());
                            }
                            AuthorizationState::Closed => {
                                return Err(TgError::AuthFailed("Session closed".to_string()));
                            }
                            _ => {}
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Updates were dropped due to slow consumption during auth;
                    // the auth state update we care about may still arrive.
                    continue;
                }
                Err(e) => {
                    return Err(TgError::Other(format!("Update channel error: {}", e)));
                }
            }
        }
    }

    async fn is_authenticated(&self) -> bool {
        *self.authenticated.lock().await
    }

    async fn get_chats(&self, scope: ChatScope) -> Result<Vec<ChatInfo>> {
        self.collect_chats(scope, is_private_chat).await
    }

    async fn get_groups(&self, scope: ChatScope) -> Result<Vec<ChatInfo>> {
        self.collect_chats(scope, is_group_chat).await
    }

    async fn get_unread_chats(&self, limit: i32) -> Result<Vec<ChatInfo>> {
        self.collect_chats(ChatScope::Main { limit }, |chat| chat.unread_count > 0)
            .await
    }

    async fn search_contacts(&self, query: &str) -> Result<Vec<ContactInfo>> {
        let client_id = self.get_client_id().await?;

        let users_enum = tdlib_rs::functions::search_contacts(query.to_string(), 50, client_id)
            .await
            .map_err(|e| TgError::TdLib(e.message))?;

        let users = unwrap_users(users_enum);
        let mut result = Vec::new();

        for user_id in users.user_ids {
            if let Ok(user_enum) = tdlib_rs::functions::get_user(user_id, client_id).await {
                let user = unwrap_user(user_enum);
                let username = user
                    .usernames
                    .as_ref()
                    .and_then(|u| u.active_usernames.first().cloned());
                let phone = if user.phone_number.is_empty() {
                    None
                } else {
                    Some(user.phone_number.clone())
                };
                result.push(ContactInfo {
                    id: user_id,
                    name: get_user_full_name(&user),
                    is_bot: Some(user_type_is_bot(&user.r#type)),
                    username,
                    phone,
                });
            }
        }
        Ok(result)
    }

    async fn find_chat_by_name(&self, name: &str) -> Result<i64> {
        let contacts = self.search_contacts(name).await?;
        contacts
            .first()
            .map(|c| c.id)
            .ok_or_else(|| TgError::ContactNotFound(name.to_string()))
    }

    async fn find_chat_by_username(&self, username: &str) -> Result<i64> {
        let client_id = self.get_client_id().await?;
        let chat_enum = tdlib_rs::functions::search_public_chat(username.to_string(), client_id)
            .await
            .map_err(|e| TgError::ContactNotFound(format!("@{username}: {}", e.message)))?;
        let chat = unwrap_chat(chat_enum);
        Ok(chat.id)
    }

    async fn find_group_by_name(&self, name: &str) -> Result<i64> {
        let client_id = self.get_client_id().await?;

        let chats_enum = tdlib_rs::functions::search_public_chats(name.to_string(), client_id)
            .await
            .map_err(|e| TgError::TdLib(e.message))?;

        let chats = unwrap_chats(chats_enum);

        for chat_id in chats.chat_ids {
            if let Ok(chat_enum) = tdlib_rs::functions::get_chat(chat_id, client_id).await {
                let chat = unwrap_chat(chat_enum);
                if chat.title.to_lowercase().contains(&name.to_lowercase()) {
                    return Ok(chat.id);
                }
            }
        }
        Err(TgError::ChatNotFound(name.to_string()))
    }

    async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        parse_mode: Option<ParseMode>,
        reply_to: Option<i64>,
    ) -> Result<SendResult> {
        use tdlib_rs::enums::Update;

        let client_id = self.get_client_id().await?;

        // Build the content before anything with a side effect, so a malformed
        // body returns here with no message sent, no draft left and no chat
        // opened.
        let content = build_text_content(text, parse_mode, client_id).await?;

        // First, ensure we have a chat open (creates private chat if needed)
        let _ = tdlib_rs::functions::create_private_chat(chat_id, true, client_id).await;

        // Subscribe to updates before sending
        let mut receiver = self.update_sender.subscribe();

        let message_enum = tdlib_rs::functions::send_message(
            chat_id,
            None,
            reply_target(reply_to),
            None,
            content,
            client_id,
        )
        .await
        .map_err(|e| TgError::TdLib(e.message))?;

        let message = unwrap_message(message_enum);
        let local_message_id = message.id;
        // Only the timeout fallbacks below report from the pending copy — they already
        // return a temporary id, and say no more about the reply than TDLib queued.
        let replied = confirmed_reply(&message, reply_to);

        // Wait for send confirmation (success or failure)
        let timeout = tokio::time::Duration::from_secs(10);
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                // Timeout - message might still be sending, return local ID
                return Ok(SendResult::single(local_message_id, message.chat_id).replying(replied));
            }

            match tokio::time::timeout(remaining, receiver.recv()).await {
                Ok(Ok(update)) => match update {
                    Update::MessageSendSucceeded(msg_update) => {
                        if msg_update.old_message_id == local_message_id {
                            // Confirmed from the message the SERVER accepted, not the
                            // pending copy: a reply dropped between the target check
                            // and delivery shows up here and nowhere else.
                            return Ok(SendResult::single(
                                msg_update.message.id,
                                msg_update.message.chat_id,
                            )
                            .replying(confirmed_reply(&msg_update.message, reply_to)));
                        }
                    }
                    Update::MessageSendFailed(msg_update)
                        if msg_update.old_message_id == local_message_id =>
                    {
                        return Err(TgError::TdLib(msg_update.error.message));
                    }
                    _ => {}
                },
                Ok(Err(_)) => {
                    // Channel closed
                    break;
                }
                Err(_) => {
                    // Timeout
                    break;
                }
            }
        }

        // Fallback - return local message ID
        Ok(SendResult::single(local_message_id, message.chat_id).replying(replied))
    }

    async fn check_reply_target(&self, chat_id: i64, message_id: i64) -> Result<()> {
        // Bounded, because getMessage on a target TDLib has not cached waits for the
        // network, and a caller whose own deadline fires first reports a failure while
        // this goes on to SEND — so its retry would deliver the message twice. Running
        // out of time here refuses with nothing sent.
        let timeout = tokio::time::Duration::from_secs(REPLY_CHECK_TIMEOUT_SECS);
        match tokio::time::timeout(
            timeout,
            self.check_reply_target_unbounded(chat_id, message_id),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(TgError::Other(format!(
                "send: could not confirm reply_to message {message_id} in chat {chat_id} within {REPLY_CHECK_TIMEOUT_SECS}s; nothing was sent"
            ))),
        }
    }

    /// Send local files as one message and report only what Telegram confirmed
    /// — per element.
    ///
    /// This is where the media path deliberately parts company with the text
    /// path above. `sendMessage` with a local file returns immediately with a
    /// *pending* message and TDLib uploads the bytes afterwards, so the text
    /// path's "timeout returns Ok with the temporary local id" would report a
    /// success for a message that may never arrive — and a caller that records
    /// that id has already filed the send as done. So here the confirmation is
    /// mandatory: `MessageSendSucceeded` for every element or an error, and an
    /// expired deadline is an error too, never a laundered Ok.
    ///
    /// An album is also N INDEPENDENT messages, which is why a failure here is
    /// never bare: every path that has already handed an element to TDLib fails
    /// with `TgError::PartialSend`, carrying which elements were delivered
    /// (never resend those), which failed (only these are safe to resend) and
    /// which are still unconfirmed (neither — check the chat). A flat failure
    /// for a send that delivered three of four photos is what makes the
    /// caller's retry deliver those three twice.
    ///
    /// The deadline is generous (`MEDIA_SEND_TIMEOUT_SECS`) because it is
    /// bounding an upload, not a round trip.
    async fn send_media_message(
        &self,
        chat_id: i64,
        caption: &str,
        parse_mode: Option<ParseMode>,
        files: &[MediaFile],
        reply_to: Option<i64>,
    ) -> Result<SendResult> {
        // Belt and braces: `media::validate_files` is the gate, but this trait
        // is public and TDLib's album limits are not recoverable mid-send.
        if files.is_empty() {
            return Err(TgError::Other(
                "send: no files to send; use a text send instead".to_string(),
            ));
        }
        if files.len() > crate::media::MAX_FILES {
            return Err(TgError::Other(format!(
                "send: {} files requested; a Telegram album carries at most {} — split the message",
                files.len(),
                crate::media::MAX_FILES
            )));
        }
        crate::media::check_voice_alone(&files.iter().map(MediaFile::kind).collect::<Vec<_>>())?;

        let client_id = self.get_client_id().await?;

        // Build the contents (and parse the caption's markup) before anything
        // with a side effect, exactly as the text path does.
        let contents = build_media_contents(caption, parse_mode, files, client_id).await?;

        let _ = tdlib_rs::functions::create_private_chat(chat_id, true, client_id).await;

        // Subscribe before sending, or a fast confirmation is missed.
        let mut receiver = self.update_sender.subscribe();

        let names: Vec<String> = files.iter().map(MediaFile::display_name).collect();

        let pending: Vec<i64> = if is_album(contents.len()) {
            let messages = unwrap_messages(
                tdlib_rs::functions::send_message_album(
                    chat_id,
                    None,
                    reply_target(reply_to),
                    None,
                    contents,
                    client_id,
                )
                .await
                .map_err(|e| TgError::TdLib(e.message))?,
            );
            let mut ids = Vec::with_capacity(files.len());
            for (i, message) in messages.messages.iter().enumerate() {
                let Some(message) = message else {
                    // TDLib reports a per-element failure as a null message.
                    // The earlier elements are already queued and uploading, so
                    // the record must say so rather than implying the whole
                    // album was refused.
                    return Err(incomplete_send_error(
                        format!(
                            "send: TDLib did not accept {} into the album; {i} of {} element(s) were queued",
                            element_label(i, &names),
                            files.len()
                        ),
                        &partly_queued_states(
                            i,
                            files.len(),
                            "TDLib did not accept this element into the album",
                        ),
                        &names,
                        chat_id,
                    ));
                };
                ids.push(message.id);
            }
            // A short list would mean waiting for fewer confirmations than
            // there are files — i.e. reporting a delivery for an element
            // nothing ever tracked.
            if ids.len() != files.len() {
                return Err(incomplete_send_error(
                    format!(
                        "send: TDLib queued {} of {} album element(s)",
                        ids.len(),
                        files.len()
                    ),
                    &partly_queued_states(
                        ids.len().min(files.len()),
                        files.len(),
                        "TDLib never queued this element",
                    ),
                    &names,
                    chat_id,
                ));
            }
            ids
        } else {
            // One file is one plain `sendMessage`: TDLib refuses a one-element
            // album, and this is also the shape a caller's retry of a single
            // remaining file takes.
            let content = contents
                .into_iter()
                .next()
                .expect("send_media_message refuses an empty file set above");
            let message = unwrap_message(
                tdlib_rs::functions::send_message(
                    chat_id,
                    None,
                    reply_target(reply_to),
                    None,
                    content,
                    client_id,
                )
                .await
                .map_err(|e| TgError::TdLib(e.message))?,
            );
            vec![message.id]
        };

        await_send_confirmations(
            &mut receiver,
            send_outcome,
            &pending,
            &names,
            chat_id,
            tokio::time::Duration::from_secs(MEDIA_SEND_TIMEOUT_SECS),
        )
        .await
        // Confirmed from the server-accepted first element (see
        // `await_send_confirmations`), never the queued copy: the upload can take
        // minutes, and a reply dropped in that window must read as unconfirmed.
        .map(|result| {
            let accepted = result.reply_to_message_id;
            result.replying(reply_to.filter(|asked| accepted == Some(*asked)))
        })
    }

    async fn get_messages(
        &self,
        chat_id: i64,
        limit: i32,
        until_message_id: Option<i64>,
    ) -> Result<Vec<MessageInfo>> {
        collect_messages_paginated(self, chat_id, limit, until_message_id).await
    }

    async fn get_messages_after(
        &self,
        chat_id: i64,
        after_message_id: i64,
        limit: i32,
    ) -> Result<Vec<MessageInfo>> {
        collect_messages_forward(self, chat_id, after_message_id, limit).await
    }

    async fn get_message(&self, chat_id: i64, message_id: i64) -> Result<MessageInfo> {
        let client_id = self.get_client_id().await?;
        let message = self.tdlib_message(client_id, chat_id, message_id).await?;
        let custom = self
            .custom_emoji(
                client_id,
                std::iter::once(message.interaction_info.as_ref()),
            )
            .await;
        Ok(self.message_info(client_id, message, &custom).await)
    }

    async fn get_available_reactions(&self, chat_id: i64, message_id: i64) -> Result<Vec<String>> {
        let client_id = self.get_client_id().await?;
        let tdlib_rs::enums::AvailableReactions::AvailableReactions(offered) =
            tdlib_rs::functions::get_message_available_reactions(
                chat_id,
                message_id,
                REACTION_ROW_SIZE,
                client_id,
            )
            .await
            .map_err(|e| {
                TgError::Other(format!(
                    "could not read which reactions message {message_id} in chat {chat_id} takes: {}",
                    e.message
                ))
            })?;
        // TDLib sorts every offered reaction into exactly one of the three
        // lists, so together they are all of them.
        Ok(offered
            .top_reactions
            .iter()
            .chain(&offered.recent_reactions)
            .chain(&offered.popular_reactions)
            .filter_map(|reaction| match &reaction.r#type {
                tdlib_rs::enums::ReactionType::Emoji(e) => Some(e.emoji.clone()),
                _ => None,
            })
            .collect())
    }

    async fn add_message_reaction(&self, chat_id: i64, message_id: i64, emoji: &str) -> Result<()> {
        let client_id = self.get_client_id().await?;
        let reaction = tdlib_rs::enums::ReactionType::Emoji(tdlib_rs::types::ReactionTypeEmoji {
            emoji: emoji.to_string(),
        });
        // Not big, and counted among the account's recent reactions, as a
        // reaction picked in a Telegram app is.
        let call = tdlib_rs::functions::add_message_reaction(
            chat_id, message_id, reaction, false, true, client_id,
        );
        self.reaction_changes
            .ask(
                chat_id,
                message_id,
                ReactionChange::Add(emoji.to_string()),
                telegrams_answer(call),
            )
            .await
    }

    async fn remove_message_reaction(
        &self,
        chat_id: i64,
        message_id: i64,
        emoji: &str,
    ) -> Result<()> {
        let client_id = self.get_client_id().await?;
        // What is listed as one emoji can be more than one TDLib reaction (a
        // custom emoji beside the standard one it stands for), and TDLib takes
        // back exactly the type it is given: so read which ones are the
        // account's, as the listing read them.
        let message = self.tdlib_message(client_id, chat_id, message_id).await?;
        let info = message.interaction_info.as_ref();
        let custom = self.custom_emoji(client_id, std::iter::once(info)).await;
        let own = reactions::chosen_types(info, &custom, emoji);
        if own.is_empty() {
            return Err(TgError::Other(format!(
                "message {message_id} in chat {chat_id} holds no reaction of the account to take back"
            )));
        }
        let calls: Vec<_> = own
            .into_iter()
            .map(|reaction| {
                telegrams_answer(tdlib_rs::functions::remove_message_reaction(
                    chat_id, message_id, reaction, client_id,
                ))
            })
            .collect();
        self.reaction_changes
            .ask(
                chat_id,
                message_id,
                ReactionChange::Remove(emoji.to_string()),
                async move {
                    for call in calls {
                        call.await?;
                    }
                    Ok(())
                },
            )
            .await
    }

    async fn earlier_reaction_change(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> Result<Option<Answered>> {
        self.reaction_changes.earlier(chat_id, message_id).await
    }

    async fn get_boundary_message_id(
        &self,
        chat_id: i64,
        timestamp: i32,
    ) -> Result<BoundaryResult> {
        let client_id = self.get_client_id().await?;
        let probe_date = boundary_probe_date(timestamp);
        match tdlib_rs::functions::get_chat_message_by_date(chat_id, probe_date, client_id).await {
            Ok(msg_enum) => Ok(boundary_from_probe(Some(unwrap_message(msg_enum).id))),
            // 404 is the documented "no such message" answer: nothing in this chat
            // predates the cutoff. Anything else is a real failure — surface it.
            Err(e) if e.code == 404 => Ok(boundary_from_probe(None)),
            Err(e) => Err(TgError::TdLib(e.message)),
        }
    }

    async fn get_chat_presence(&self, chat_id: i64) -> Result<ChatPresence> {
        let client_id = self.get_client_id().await?;
        let chat = tdlib_rs::functions::get_chat(chat_id, client_id)
            .await
            .map(unwrap_chat)
            .map_err(|e| TgError::TdLib(e.message))?;
        Ok(chat_presence(&chat))
    }

    async fn find_chat_presence(&self, chat_id: i64) -> Result<Option<ChatPresence>> {
        let client_id = self.get_client_id().await?;
        match tdlib_rs::functions::get_chat(chat_id, client_id).await {
            Ok(chat) => Ok(Some(chat_presence(&unwrap_chat(chat)))),
            // TDLib's answer for a valid id it has never seen
            // (`DialogManager::check_dialog_access`, `load_dialog`). An
            // invalid id ("Invalid chat identifier specified") stays an error.
            Err(e) if is_unknown_chat(&e) => Ok(None),
            Err(e) => Err(TgError::TdLib(e.message)),
        }
    }

    async fn delete_chat_history(&self, chat_id: i64) -> Result<()> {
        let client_id = self.get_client_id().await?;
        // Bounded, because the answer waits for Telegram, `tg serve` holds its
        // client lock meanwhile, and nothing else is served while Telegram is
        // out of reach. TDLib has deleted the chat on its side before it asks
        // Telegram, and keeps the request in its binlog until Telegram answers
        // (`delete_dialog_history_on_server`'s log event), so a delete that
        // runs out of time here is not lost.
        let timeout = tokio::time::Duration::from_secs(DELETE_CHAT_TIMEOUT_SECS);
        match tokio::time::timeout(
            timeout,
            tdlib_rs::functions::delete_chat_history(chat_id, true, false, client_id),
        )
        .await
        {
            Ok(result) => result.map_err(|e| TgError::TdLib(e.message)),
            Err(_) => Err(TgError::Other(format!(
                "Telegram has not confirmed it within {DELETE_CHAT_TIMEOUT_SECS}s; TDLib has deleted the chat on its side and keeps asking Telegram until it answers"
            ))),
        }
    }

    async fn find_chat_standing(&self, chat_id: i64) -> Result<Option<ChatStanding>> {
        use tdlib_rs::enums::{ChatActionBar, ChatType};
        let client_id = self.get_client_id().await?;
        let chat = match tdlib_rs::functions::get_chat(chat_id, client_id).await {
            Ok(chat) => unwrap_chat(chat),
            Err(e) if is_unknown_chat(&e) => return Ok(None),
            Err(e) => return Err(TgError::TdLib(e.message)),
        };
        let status = match &chat.r#type {
            ChatType::BasicGroup(g) => {
                let tdlib_rs::enums::BasicGroup::BasicGroup(group) =
                    tdlib_rs::functions::get_basic_group(g.basic_group_id, client_id)
                        .await
                        .map_err(|e| TgError::TdLib(e.message))?;
                Some(group.status)
            }
            ChatType::Supergroup(g) => {
                let tdlib_rs::enums::Supergroup::Supergroup(group) =
                    tdlib_rs::functions::get_supergroup(g.supergroup_id, client_id)
                        .await
                        .map_err(|e| TgError::TdLib(e.message))?;
                Some(group.status)
            }
            ChatType::Private(_) | ChatType::Secret(_) => None,
        };
        Ok(Some(ChatStanding {
            kind: chat_type_kind(&chat.r#type),
            can_report_spam: matches!(
                chat.action_bar,
                Some(ChatActionBar::ReportSpam(_) | ChatActionBar::ReportAddBlock(_))
            ),
            is_member: status.as_ref().is_none_or(is_member_status),
        }))
    }

    async fn report_chat_spam(&self, chat_id: i64) -> Result<SpamReport> {
        let client_id = self.get_client_id().await?;
        // With no option, no messages and no text, TDLib reports from the
        // chat's bar when it offers "Report spam"
        // (`DialogManager::report_dialog`, `report_dialog_from_action_bar`).
        let answer = tokio::time::timeout(
            tokio::time::Duration::from_secs(CHAT_ACT_TIMEOUT_SECS),
            tdlib_rs::functions::report_chat(chat_id, String::new(), vec![], String::new(), client_id),
        )
        .await
        .map_err(|_| {
            TgError::Other(format!(
                "Telegram has not answered within {CHAT_ACT_TIMEOUT_SECS}s; TDLib has hidden the chat's bar and keeps asking Telegram until it answers"
            ))
        })?
        .map_err(tdlib_refused)?;
        Ok(match answer {
            tdlib_rs::enums::ReportChatResult::Ok => SpamReport::Reported,
            _ => SpamReport::MenuOffered,
        })
    }

    async fn set_message_sender_blocked(&self, sender_id: i64, blocked: bool) -> Result<()> {
        use tdlib_rs::enums::{BlockList, MessageSender};
        use tdlib_rs::types::{MessageSenderChat, MessageSenderUser};
        let client_id = self.get_client_id().await?;
        let sender = if sender_id > 0 {
            MessageSender::User(MessageSenderUser { user_id: sender_id })
        } else {
            MessageSender::Chat(MessageSenderChat { chat_id: sender_id })
        };
        let block_list = blocked.then_some(BlockList::Main);
        tdlib_rs::functions::set_message_sender_block_list(sender, block_list, client_id)
            .await
            .map_err(tdlib_refused)
    }

    async fn leave_chat(&self, chat_id: i64) -> Result<()> {
        let client_id = self.get_client_id().await?;
        tokio::time::timeout(
            tokio::time::Duration::from_secs(CHAT_ACT_TIMEOUT_SECS),
            tdlib_rs::functions::leave_chat(chat_id, client_id),
        )
        .await
        .map_err(|_| {
            TgError::Other(format!(
                "Telegram has not answered within {CHAT_ACT_TIMEOUT_SECS}s, so whether the account left is not known yet"
            ))
        })?
        .map_err(tdlib_refused)
    }

    async fn download_message_media(
        &self,
        chat_id: i64,
        message_id: i64,
        options: DownloadOptions,
    ) -> Result<DownloadReport> {
        let client_id = self.get_client_id().await?;
        let message_enum = tdlib_rs::functions::get_message(chat_id, message_id, client_id)
            .await
            .map_err(|e| TgError::TdLib(e.message))?;
        let message = unwrap_message(message_enum);
        let extracted = extract_message_data(&message.content);
        let output_dir = ensure_output_dir(&options.output_dir)?;

        if extracted.download_files.is_empty() {
            return Ok(DownloadReport {
                chat_id,
                message_id,
                status: DownloadStatus::NoDownloadableMedia,
                output_dir: canonical_path_string(&output_dir),
                content_type: extracted.content_type,
                content: extracted.content,
                files: vec![],
            });
        }

        let mut file_results = Vec::new();
        let mut any_failed = false;
        let mut any_renamed = false;
        let multi_file = extracted.download_files.len() > 1;

        for (index, file_ref) in extracted.download_files.iter().enumerate() {
            let downloaded = tdlib_rs::functions::download_file(
                file_ref.file_id,
                options.priority,
                0,
                0,
                true,
                client_id,
            )
            .await
            .map_err(|e| TgError::TdLib(e.message));

            let mut result = DownloadedFileResult {
                file_id: file_ref.file_id,
                is_primary: file_ref.is_primary,
                status: DownloadStatus::Downloaded,
                role: file_ref.role.clone(),
                file_name: file_ref.file_name.clone(),
                mime_type: file_ref.mime_type.clone(),
                size_bytes: file_ref.size_bytes,
                expected_size_bytes: file_ref.expected_size_bytes,
                source_path: None,
                saved_path: None,
                note: None,
            };

            let file = match downloaded {
                Ok(file_enum) => unwrap_file(file_enum),
                Err(err) => {
                    any_failed = true;
                    result.status = DownloadStatus::Failed;
                    result.note = Some(err.to_string());
                    file_results.push(result);
                    continue;
                }
            };

            result.size_bytes = file.size;
            result.expected_size_bytes = file.expected_size;
            result.source_path =
                non_empty(&file.local.path).map(|path| canonical_path_string(Path::new(&path)));

            let source_path = match non_empty(&file.local.path) {
                Some(path) => PathBuf::from(path),
                None => {
                    any_failed = true;
                    result.status = DownloadStatus::Failed;
                    result.note = Some("TDLib returned empty local file path".to_string());
                    file_results.push(result);
                    continue;
                }
            };

            if !source_path.exists() {
                any_failed = true;
                result.status = DownloadStatus::Failed;
                result.note = Some(format!(
                    "Downloaded source file not found: {}",
                    source_path.display()
                ));
                file_results.push(result);
                continue;
            }

            let filename = build_download_filename(
                chat_id,
                message_id,
                file_ref,
                extracted.content_type.as_deref(),
                multi_file,
                index + 1,
            );
            let mut destination = output_dir.join(filename);

            if destination.exists() {
                match files_match_sha256(&source_path, &destination) {
                    Ok(true) => {
                        result.status = DownloadStatus::SkippedSameHash;
                        result.saved_path = Some(canonical_path_string(&destination));
                        result.note = Some("Existing file has matching SHA256".to_string());
                        file_results.push(result);
                        continue;
                    }
                    Ok(false) => {
                        destination = next_available_path(&destination);
                        any_renamed = true;
                        result.status = DownloadStatus::RenamedConflict;
                    }
                    Err(err) => {
                        any_failed = true;
                        result.status = DownloadStatus::Failed;
                        result.note = Some(format!("Failed to compare SHA256: {err}"));
                        file_results.push(result);
                        continue;
                    }
                }
            }

            if let Err(err) = std::fs::copy(&source_path, &destination) {
                any_failed = true;
                result.status = DownloadStatus::Failed;
                result.note = Some(format!(
                    "Failed to copy {} to {}: {}",
                    source_path.display(),
                    destination.display(),
                    err
                ));
                file_results.push(result);
                continue;
            }

            result.saved_path = Some(canonical_path_string(&destination));
            file_results.push(result);
        }

        let status = if any_failed {
            DownloadStatus::Failed
        } else if any_renamed {
            DownloadStatus::RenamedConflict
        } else if file_results
            .iter()
            .all(|result| result.status == DownloadStatus::SkippedSameHash)
        {
            DownloadStatus::SkippedSameHash
        } else {
            DownloadStatus::Downloaded
        };

        Ok(DownloadReport {
            chat_id,
            message_id,
            status,
            output_dir: canonical_path_string(&output_dir),
            content_type: extracted.content_type,
            content: extracted.content,
            files: file_results,
        })
    }

    async fn get_me(&self) -> Result<crate::output::UserInfo> {
        let client_id = self.get_client_id().await?;
        let user_enum = tdlib_rs::functions::get_me(client_id)
            .await
            .map_err(|e| TgError::TdLib(e.message))?;
        let tdlib_rs::enums::User::User(user) = user_enum;
        let is_bot = user_type_is_bot(&user.r#type);
        let username = user
            .usernames
            .map(|u| u.editable_username)
            .filter(|u| !u.is_empty());
        let phone = if user.phone_number.is_empty() {
            None
        } else {
            Some(user.phone_number)
        };
        Ok(crate::output::UserInfo {
            id: user.id,
            first_name: user.first_name,
            last_name: user.last_name,
            is_bot: Some(is_bot),
            username,
            phone,
        })
    }

    async fn get_user(&self, user_id: i64) -> Result<UserProfile> {
        let client_id = self.get_client_id().await?;
        let read = tdlib_rs::functions::get_user(user_id, client_id);
        let timeout = tokio::time::Duration::from_secs(USER_READ_TIMEOUT_SECS);
        match tokio::time::timeout(timeout, read).await {
            Ok(Ok(user)) => Ok(UserProfile::from_user(&unwrap_user(user))),
            Ok(Err(e)) => Err(tdlib_refused(e)),
            Err(_) => Err(TgError::Other(format!(
                "user {user_id} could not be read within {USER_READ_TIMEOUT_SECS}s"
            ))),
        }
    }

    async fn mark_chat_as_read(&self, chat_id: i64) -> Result<()> {
        let client_id = self.get_client_id().await?;

        // Get the last message to mark as read
        let chat_enum = tdlib_rs::functions::get_chat(chat_id, client_id)
            .await
            .map_err(|e| TgError::TdLib(e.message))?;

        let chat = unwrap_chat(chat_enum);

        if let Some(last_message) = chat.last_message {
            tdlib_rs::functions::view_messages(
                chat_id,
                vec![last_message.id],
                None,
                true,
                client_id,
            )
            .await
            .map_err(|e| TgError::TdLib(e.message))?;
        }

        Ok(())
    }

    async fn mark_chat_as_unread(&self, chat_id: i64) -> Result<()> {
        let client_id = self.get_client_id().await?;
        tdlib_rs::functions::toggle_chat_is_marked_as_unread(chat_id, true, client_id)
            .await
            .map_err(|e| TgError::TdLib(e.message))?;
        Ok(())
    }
}

fn extract_message_text(content: &tdlib_rs::enums::MessageContent) -> Option<String> {
    Some(extract_message_data(content).text)
}

fn ensure_output_dir(path: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(path)?;
    if let Ok(canonical) = path.canonicalize() {
        return Ok(canonical);
    }

    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(absolute)
}

fn canonical_path_string(path: &Path) -> String {
    if let Ok(canonical) = path.canonicalize() {
        return canonical.to_string_lossy().to_string();
    }

    if path.is_absolute() {
        return path.to_string_lossy().to_string();
    }

    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path).to_string_lossy().to_string(),
        Err(_) => path.to_string_lossy().to_string(),
    }
}

fn sanitize_filename(name: &str) -> String {
    let trimmed = name.trim();
    let fallback = "download";
    let source = if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    };
    source
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ if ch.is_control() => '_',
            _ => ch,
        })
        .collect::<String>()
}

fn mime_extension(mime: &str) -> Option<&'static str> {
    match mime {
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/gif" => Some("gif"),
        "video/mp4" => Some("mp4"),
        "audio/mpeg" => Some("mp3"),
        "audio/ogg" => Some("ogg"),
        "audio/mp4" => Some("m4a"),
        "application/pdf" => Some("pdf"),
        _ => None,
    }
}

fn content_type_extension(content_type: Option<&str>) -> Option<&'static str> {
    match content_type {
        Some("photo") => Some("jpg"),
        Some("video") | Some("video_note") | Some("animation") => Some("mp4"),
        Some("audio") => Some("mp3"),
        Some("voice") => Some("ogg"),
        Some("sticker") => Some("webp"),
        _ => None,
    }
}

fn build_download_filename(
    chat_id: i64,
    message_id: i64,
    file_ref: &MessageFileRef,
    content_type: Option<&str>,
    multi_file: bool,
    index: usize,
) -> String {
    let base_name = file_ref
        .file_name
        .as_deref()
        .map(sanitize_filename)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("chat{chat_id}_message{message_id}_file{}", file_ref.file_id));

    let path = Path::new(&base_name);
    let mut stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| base_name.clone());
    let mut ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty());

    if multi_file {
        if file_ref.is_primary {
            stem.push_str("__primary");
        } else {
            stem.push_str(&format!("__file{index}"));
        }
    }

    if ext.is_none() {
        ext = file_ref
            .mime_type
            .as_deref()
            .and_then(mime_extension)
            .map(ToOwned::to_owned)
            .or_else(|| content_type_extension(content_type).map(ToOwned::to_owned))
            .or_else(|| Some("bin".to_string()));
    }

    format!("{stem}.{}", ext.unwrap_or_else(|| "bin".to_string()))
}

fn next_available_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let ext = path.extension().map(|s| s.to_string_lossy().to_string());

    let mut counter = 1u32;
    loop {
        let candidate_name = match &ext {
            Some(ext) => format!("{stem} ({counter}).{ext}"),
            None => format!("{stem} ({counter})"),
        };
        let candidate = parent.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
        counter = counter.saturating_add(1);
    }
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    use std::process::Command;

    let output = Command::new("shasum")
        .arg("-a")
        .arg("256")
        .arg(path)
        .output();

    let output = match output {
        Ok(output) => output,
        Err(_) => {
            // Fallback for Linux environments where sha256sum is available.
            Command::new("sha256sum").arg(path).output()?
        }
    };

    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "failed to compute SHA256 for {}",
            path.display()
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let hash = stdout
        .split_whitespace()
        .next()
        .ok_or_else(|| std::io::Error::other("invalid hash output"))?;
    Ok(hash.to_string())
}

fn files_match_sha256(left: &Path, right: &Path) -> std::io::Result<bool> {
    Ok(sha256_file(left)? == sha256_file(right)?)
}

pub(crate) fn format_timestamp(timestamp: impl Into<i64>) -> String {
    use chrono::{DateTime, SecondsFormat, Utc};

    DateTime::<Utc>::from_timestamp(timestamp.into(), 0)
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Secs, true))
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
pub mod mock {
    use super::*;

    #[derive(Clone, Copy, PartialEq)]
    pub enum AuthState {
        WaitPhone,
        WaitCode,
        WaitPassword,
        Ready,
    }

    pub struct MockClient {
        pub authenticated: std::sync::Mutex<bool>,
        pub phone_sent: std::sync::Mutex<bool>,
        pub auth_state: std::sync::Mutex<AuthState>,
        /// Main's private chats and groups.
        pub chats: Vec<ChatInfo>,
        pub groups: Vec<ChatInfo>,
        /// Archive's, which only `ChatScope::All` lists.
        pub archived_chats: Vec<ChatInfo>,
        pub archived_groups: Vec<ChatInfo>,
        pub contacts: Vec<ContactInfo>,
        pub messages: Vec<MessageInfo>,
        pub inaccessible_chat_ids: Vec<i64>,
        /// Result returned by `get_boundary_message_id`
        pub boundary_result: BoundaryResult,
        /// Tracks how many times `get_messages` has been called
        pub get_messages_call_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// Tracks how many times `get_messages_after` has been called
        pub get_messages_after_call_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// Tracks how many times `get_boundary_message_id` has been called
        pub get_boundary_call_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// Records every send as `(chat_id, text, parse_mode)`
        pub sent: std::sync::Mutex<Vec<(i64, String, Option<ParseMode>)>>,
        /// Records every media send as `(chat_id, caption, parse_mode, files)`.
        /// Separate from `sent` on purpose: a test that asserts a text send
        /// happened must not pass because a media send did.
        pub media_sent: std::sync::Mutex<Vec<MediaSendRecord>>,
        /// The `reply_to` of every send, text and media alike, in order.
        pub replies_sent: std::sync::Mutex<Vec<Option<i64>>>,
        /// Every `check_reply_target` call as `(chat_id, message_id)`.
        pub reply_checks: std::sync::Mutex<Vec<(i64, i64)>>,
        /// Successive `get_chat_presence` answers per chat, consumed in order;
        /// the last one repeats. A chat with none is a listed private chat
        /// with a last message — never deleted.
        pub chat_presence: std::sync::Mutex<std::collections::HashMap<i64, Vec<ChatPresence>>>,
        /// Chats whose `get_chat_presence` fails.
        pub presence_error_chat_ids: Vec<i64>,
        /// Tracks how many times `get_chat_presence` has been called
        pub get_chat_presence_call_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// What `find_chat_presence` answers per chat; a chat with none is
        /// one TDLib does not know. As in TDLib, reading a chat's history from
        /// its end gives one without a last message its newest message's
        /// date, and `delete_chat_history` leaves it in no list without one.
        pub known_chats: std::sync::Mutex<std::collections::HashMap<i64, ChatPresence>>,
        /// When set, `find_chat_presence` fails with this as TDLib's error.
        pub find_chat_error: Option<String>,
        /// When set, reading a chat's history from its end leaves the chat
        /// without a last message, though the read found one.
        pub history_leaves_no_last_message: bool,
        /// When set, `delete_chat_history` is refused with this as TDLib's
        /// reason, and changes nothing.
        pub delete_refusal: Option<String>,
        /// When set, Telegram does not confirm `delete_chat_history` in time,
        /// after TDLib deleted the chat on its side.
        pub delete_unconfirmed: bool,
        /// Every chat `delete_chat_history` was asked to delete, refused ones too.
        pub deleted_chats: std::sync::Mutex<Vec<i64>>,
        /// What `find_chat_standing` answers per chat; a chat with none is one
        /// TDLib does not know. As in TDLib, a spam report hides the chat's
        /// bar, blocking a user hides the bar of the chat with them, and
        /// leaving a group ends the membership.
        pub standings: std::sync::Mutex<std::collections::HashMap<i64, ChatStanding>>,
        /// The senders TDLib knows; `set_message_sender_blocked` refuses any
        /// other as TDLib does ("Unknown user identifier specified").
        pub known_senders: Vec<i64>,
        /// When set, `report_chat_spam`, `set_message_sender_blocked` and
        /// `leave_chat` are refused with this as TDLib's error, and change
        /// nothing.
        pub act_refusal: Option<TdLibError>,
        /// When set, `report_chat_spam` lands on Telegram's report menu and
        /// reports nothing, as when the bar went in the meantime.
        pub report_offers_menu: bool,
        /// Every chat `report_chat_spam` was asked to report, refused ones too.
        pub reported_chats: std::sync::Mutex<Vec<i64>>,
        /// Every `set_message_sender_blocked` call as `(sender_id, blocked)`,
        /// refused ones too.
        pub block_calls: std::sync::Mutex<Vec<(i64, bool)>>,
        /// Every chat `leave_chat` was asked to leave, refused ones too.
        pub left_chats: std::sync::Mutex<Vec<i64>>,
        /// The reactions a message carries, by `(chat_id, message_id)`. What
        /// `get_message` reports, and what a reaction call changes.
        pub reactions:
            std::sync::Mutex<std::collections::HashMap<(i64, i64), Vec<MessageReactionInfo>>>,
        /// The emoji this Telegram offers, in its own spelling. Like TDLib,
        /// `add_message_reaction` takes these bytes and no others.
        pub available_reactions: Vec<String>,
        /// When set, every reaction call is refused with this as Telegram's
        /// reason.
        pub reaction_refusal: Option<String>,
        /// When set, a reaction call is accepted and changes nothing: the case
        /// the read-back exists for.
        pub reactions_take_no_effect: bool,
        /// Every reaction call the client was asked for, refused ones too.
        pub reaction_calls: std::sync::Mutex<Vec<ReactionCall>>,
        /// When set, Telegram answers the reaction changes it is asked for in
        /// turn, each with the next answer a test sends; until then a change
        /// is pending, as TdLibClient keeps it. Unset, Telegram answers ok at
        /// once.
        pub telegram_answers:
            Option<Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Answer>>>>,
        /// The reaction changes Telegram has not answered, kept as
        /// TdLibClient keeps them.
        pub reaction_changes: Arc<ReactionChanges>,
        /// Tracks how many times `get_message` has been called
        pub get_message_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// The users TDLib knows; `get_user` refuses any other as TDLib does
        /// (400 "User not found").
        pub users: Vec<UserProfile>,
        /// When set, `get_user` is refused with this as TDLib's error.
        pub user_refusal: Option<TdLibError>,
        /// When set, `get_me` panics with this.
        pub get_me_panics: Option<String>,
        /// What `tg serve` meets while it runs on this client.
        pub serving: Serving,
    }

    /// What `tg serve` meets in TDLib as it starts, polls and ends.
    pub struct Serving {
        /// TDLib's updates. As TDLib does, the client's end sends `Closed`.
        pub updates: broadcast::Sender<tdlib_rs::enums::Update>,
        /// When set, TDLib does not start.
        pub start_error: Option<fn() -> TgError>,
        pub synced: Synced,
        pub poll: PollMeets,
        /// How often the chats were listed, the one chat opened and its messages viewed.
        pub listed: Arc<std::sync::atomic::AtomicUsize>,
        pub opened: Arc<std::sync::atomic::AtomicUsize>,
        pub viewed: std::sync::atomic::AtomicI64,
        /// Each limit on TDLib's files it was given.
        pub files_limits: Arc<std::sync::Mutex<Vec<Option<u32>>>>,
        /// When set, TDLib refuses the limit.
        pub limit_error: Option<fn() -> TgError>,
        /// How often it was shut down.
        pub shutdowns: Arc<std::sync::atomic::AtomicUsize>,
    }

    /// What the reaction poll meets. All but the first three have one chat, due at once.
    #[derive(Clone, Copy)]
    pub enum PollMeets {
        NoChat,
        /// The poll panics with this.
        Panic(&'static str),
        /// The chats cannot be listed.
        NoList(fn() -> TgError),
        /// Polling the chat lowers its unread messages: TDLib marked one read.
        ARead,
        /// The chat's state cannot be read once it was opened.
        NoState(fn() -> TgError),
        /// The chat never closes.
        NoClose(fn() -> TgError),
    }

    impl Default for Serving {
        fn default() -> Self {
            Self {
                updates: broadcast::channel(16).0,
                start_error: None,
                synced: Synced::Done,
                poll: PollMeets::NoChat,
                listed: Arc::default(),
                opened: Arc::default(),
                viewed: 0.into(),
                files_limits: Arc::default(),
                limit_error: None,
                shutdowns: Arc::default(),
            }
        }
    }

    #[async_trait]
    impl crate::commands::serve::ServedClient for MockClient {
        async fn start(&mut self) -> Result<()> {
            self.serving.start_error.map_or(Ok(()), |e| Err(e()))
        }

        async fn limit_files(&self, max_mib: Option<u32>) -> Result<()> {
            self.serving.files_limits.lock().unwrap().push(max_mib);
            self.serving.limit_error.map_or(Ok(()), |e| Err(e()))
        }

        async fn wait_for_sync(&mut self) -> Synced {
            self.serving.synced
        }

        fn updates(&self) -> broadcast::Sender<tdlib_rs::enums::Update> {
            self.serving.updates.clone()
        }

        async fn shutdown(&mut self) {
            use tdlib_rs::enums::{AuthorizationState, Update};
            self.serving.shutdowns.fetch_add(1, Ordering::SeqCst);
            let _ = self.serving.updates.send(Update::AuthorizationState(
                tdlib_rs::types::UpdateAuthorizationState {
                    authorization_state: AuthorizationState::Closed,
                },
            ));
        }
    }

    #[async_trait]
    impl reaction_poll::PollSource for MockClient {
        async fn poll_chat_ids(&self) -> Result<Vec<i64>> {
            self.serving.listed.fetch_add(1, Ordering::SeqCst);
            match self.serving.poll {
                PollMeets::NoChat => Ok(vec![]),
                PollMeets::Panic(message) => panic!("{message}"),
                PollMeets::NoList(e) => Err(e()),
                _ => Ok(vec![-1_001_234_500_777]),
            }
        }

        async fn poll_chat_state(&self, _chat_id: i64) -> Result<reaction_poll::ChatState> {
            let opened = self.serving.opened.load(Ordering::SeqCst) > 0;
            if let PollMeets::NoState(e) = self.serving.poll
                && opened
            {
                return Err(e());
            }
            Ok(reaction_poll::ChatState {
                is_group: true,
                reactions_allowed: true,
                last_message_date: Some(chrono::Utc::now().timestamp()),
                read: reaction_poll::ReadState {
                    unread_messages: 3 - self.serving.viewed.load(Ordering::SeqCst),
                    ..Default::default()
                },
            })
        }

        async fn local_recent_messages(
            &self,
            _chat_id: i64,
            since: i64,
            _limit: usize,
        ) -> Result<Vec<reaction_poll::RecentMessage>> {
            Ok(vec![reaction_poll::RecentMessage {
                id: 7 << 20,
                date: since + 1,
                has_reactions: false,
                is_live_location: false,
            }])
        }

        async fn poll_open_chat(&self, _chat_id: i64) -> Result<()> {
            self.serving.opened.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn report_viewed(&self, _chat_id: i64, _message_ids: &[i64]) -> Result<()> {
            if matches!(self.serving.poll, PollMeets::ARead) {
                self.serving.viewed.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }

        async fn poll_close_chat(&self, _chat_id: i64) -> Result<()> {
            match self.serving.poll {
                PollMeets::NoClose(e) => Err(e()),
                _ => Ok(()),
            }
        }
    }

    /// What the mock lists for `scope`: Main's rows as given, or both lists'
    /// with `archived` on each, as `TdLibClient` lists them.
    fn listed(main: &[ChatInfo], archive: &[ChatInfo], scope: ChatScope) -> Vec<ChatInfo> {
        match scope {
            ChatScope::Main { limit } => main.iter().take(limit as usize).cloned().collect(),
            ChatScope::All => main
                .iter()
                .map(|c| (c, false))
                .chain(archive.iter().map(|c| (c, true)))
                .map(|(c, archived)| ChatInfo {
                    archived: Some(archived),
                    ..c.clone()
                })
                .collect(),
        }
    }

    /// One recorded media send: `(chat_id, caption, parse_mode, files)`.
    pub type MediaSendRecord = (i64, String, Option<ParseMode>, Vec<MediaFile>);

    /// One recorded reaction call: `(chat_id, message_id, emoji)`.
    #[derive(Debug, Clone, PartialEq)]
    pub enum ReactionCall {
        Added(i64, i64, String),
        Removed(i64, i64, String),
    }

    impl MockClient {
        /// [`MockClient::act_refusal`], as TDLib refuses.
        fn refuse_act(&self) -> Result<()> {
            match &self.act_refusal {
                Some(tdlib) => Err(TgError::TdLibRefused {
                    message: tdlib.message.clone(),
                    tdlib: tdlib.clone(),
                }),
                None => Ok(()),
            }
        }

        /// Ask this mock's Telegram for a change TDLib's copy already shows.
        async fn ask_telegram(
            &self,
            chat_id: i64,
            message_id: i64,
            change: ReactionChange,
        ) -> Result<()> {
            let answers = self.telegram_answers.clone();
            let telegram = async move {
                match answers {
                    None => Ok(()),
                    Some(answers) => answers
                        .lock()
                        .await
                        .recv()
                        .await
                        .unwrap_or_else(|| Err("the test dropped Telegram".to_string())),
                }
            };
            self.reaction_changes
                .ask(chat_id, message_id, change, telegram)
                .await
        }

        pub fn with_state(state: AuthState) -> Self {
            let client = Self::default();
            *client.auth_state.lock().unwrap() = state;
            client
        }

        pub async fn phone_submitted(&self) -> bool {
            *self.phone_sent.lock().unwrap()
        }
    }

    impl Default for MockClient {
        fn default() -> Self {
            Self {
                authenticated: std::sync::Mutex::new(false),
                phone_sent: std::sync::Mutex::new(false),
                auth_state: std::sync::Mutex::new(AuthState::WaitPhone),
                chats: vec![
                    ChatInfo {
                        id: 1,
                        name: "John Doe".to_string(),
                        is_bot: Some(false),
                        is_channel: false,
                        unread_count: 2,
                        last_message: Some("Hello!".to_string()),
                        archived: None,
                    },
                    ChatInfo {
                        id: 2,
                        name: "Jane Smith".to_string(),
                        is_bot: Some(false),
                        is_channel: false,
                        unread_count: 0,
                        last_message: None,
                        archived: None,
                    },
                ],
                groups: vec![
                    ChatInfo {
                        id: 100,
                        name: "Family Chat".to_string(),
                        is_bot: Some(false),
                        is_channel: false,
                        unread_count: 5,
                        last_message: Some("See you tomorrow".to_string()),
                        archived: None,
                    },
                    // Read, so `unread` lists the same chats with or without it.
                    ChatInfo {
                        id: -1001234567890,
                        name: "Town Feed".to_string(),
                        is_bot: None,
                        is_channel: true,
                        unread_count: 0,
                        last_message: Some("Road works on Mill Lane".to_string()),
                        archived: None,
                    },
                ],
                archived_chats: vec![ChatInfo {
                    id: 3,
                    name: "Old Classmate".to_string(),
                    is_bot: Some(false),
                    is_channel: false,
                    unread_count: 0,
                    last_message: Some("Long time no see".to_string()),
                    archived: Some(true),
                }],
                archived_groups: vec![ChatInfo {
                    id: 101,
                    name: "Book Club 2019".to_string(),
                    is_bot: None,
                    is_channel: false,
                    unread_count: 0,
                    last_message: None,
                    archived: Some(true),
                }],
                contacts: vec![
                    ContactInfo {
                        id: 1,
                        name: "John Doe".to_string(),
                        is_bot: Some(false),
                        username: Some("johndoe".to_string()),
                        phone: Some("+1234567890".to_string()),
                    },
                    ContactInfo {
                        id: 2,
                        name: "Jane Smith".to_string(),
                        is_bot: Some(false),
                        username: None,
                        phone: None,
                    },
                ],
                inaccessible_chat_ids: vec![],
                boundary_result: BoundaryResult::None,
                get_messages_call_count: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(
                    0,
                )),
                get_messages_after_call_count: std::sync::Arc::new(
                    std::sync::atomic::AtomicUsize::new(0),
                ),
                get_boundary_call_count: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(
                    0,
                )),
                sent: std::sync::Mutex::new(Vec::new()),
                media_sent: std::sync::Mutex::new(Vec::new()),
                replies_sent: std::sync::Mutex::new(Vec::new()),
                reply_checks: std::sync::Mutex::new(Vec::new()),
                chat_presence: std::sync::Mutex::new(std::collections::HashMap::new()),
                presence_error_chat_ids: vec![],
                get_chat_presence_call_count: std::sync::Arc::new(
                    std::sync::atomic::AtomicUsize::new(0),
                ),
                known_chats: std::sync::Mutex::new(std::collections::HashMap::new()),
                find_chat_error: None,
                history_leaves_no_last_message: false,
                delete_refusal: None,
                delete_unconfirmed: false,
                deleted_chats: std::sync::Mutex::new(Vec::new()),
                standings: std::sync::Mutex::new(std::collections::HashMap::new()),
                known_senders: vec![],
                act_refusal: None,
                report_offers_menu: false,
                reported_chats: std::sync::Mutex::new(Vec::new()),
                block_calls: std::sync::Mutex::new(Vec::new()),
                left_chats: std::sync::Mutex::new(Vec::new()),
                reactions: std::sync::Mutex::new(std::collections::HashMap::new()),
                // Telegram's spellings: its heart carries no variation selector.
                available_reactions: vec![
                    "👍".to_string(),
                    "\u{2764}".to_string(),
                    "🔥".to_string(),
                ],
                reaction_refusal: None,
                reactions_take_no_effect: false,
                reaction_calls: std::sync::Mutex::new(Vec::new()),
                telegram_answers: None,
                reaction_changes: Arc::new(ReactionChanges::default()),
                get_message_calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                users: vec![],
                user_refusal: None,
                get_me_panics: None,
                serving: Serving::default(),
                messages: vec![
                    MessageInfo {
                        id: 1,
                        chat_id: 1,
                        sender_id: Some(100),
                        sender: "John Doe".to_string(),
                        sender_is_bot: Some(false),
                        text: "Hello!".to_string(),
                        marks: vec![],
                        date: "1h ago".to_string(),
                        timestamp: 0,
                        is_outgoing: false,
                        edit_date: None,
                        content_type: Some("text".to_string()),
                        is_downloadable: false,
                        download_files: vec![],
                        content: None,
                        reply_to_message_id: None,
                        media_album_id: None,
                        reactions: vec![],
                    },
                    MessageInfo {
                        id: 2,
                        chat_id: 1,
                        sender_id: Some(200),
                        sender: "You".to_string(),
                        sender_is_bot: Some(false),
                        text: "Hi there!".to_string(),
                        marks: vec![],
                        date: "30m ago".to_string(),
                        timestamp: 0,
                        is_outgoing: true,
                        edit_date: None,
                        content_type: Some("text".to_string()),
                        is_downloadable: false,
                        download_files: vec![],
                        content: None,
                        reply_to_message_id: None,
                        media_album_id: None,
                        reactions: vec![],
                    },
                ],
            }
        }
    }

    #[async_trait]
    impl TelegramClient for MockClient {
        async fn authenticate(&mut self) -> Result<()> {
            let state = *self.auth_state.lock().unwrap();
            match state {
                AuthState::WaitPhone => {
                    *self.phone_sent.lock().unwrap() = true;
                    Ok(())
                }
                AuthState::WaitCode | AuthState::WaitPassword => {
                    // Simulate code/password entry success
                    *self.authenticated.lock().unwrap() = true;
                    Ok(())
                }
                AuthState::Ready => {
                    *self.authenticated.lock().unwrap() = true;
                    Ok(())
                }
            }
        }

        async fn is_authenticated(&self) -> bool {
            *self.authenticated.lock().unwrap()
        }

        async fn get_chats(&self, scope: ChatScope) -> Result<Vec<ChatInfo>> {
            Ok(listed(&self.chats, &self.archived_chats, scope))
        }

        async fn get_groups(&self, scope: ChatScope) -> Result<Vec<ChatInfo>> {
            Ok(listed(&self.groups, &self.archived_groups, scope))
        }

        async fn get_unread_chats(&self, limit: i32) -> Result<Vec<ChatInfo>> {
            Ok(self
                .chats
                .iter()
                .chain(self.groups.iter())
                .filter(|c| c.unread_count > 0)
                .take(limit as usize)
                .cloned()
                .collect())
        }

        async fn search_contacts(&self, query: &str) -> Result<Vec<ContactInfo>> {
            Ok(self
                .contacts
                .iter()
                .filter(|c| c.name.to_lowercase().contains(&query.to_lowercase()))
                .cloned()
                .collect())
        }

        async fn find_chat_by_name(&self, name: &str) -> Result<i64> {
            self.contacts
                .iter()
                .find(|c| c.name.to_lowercase().contains(&name.to_lowercase()))
                .map(|c| c.id)
                .ok_or_else(|| TgError::ContactNotFound(name.to_string()))
        }

        async fn find_chat_by_username(&self, username: &str) -> Result<i64> {
            self.contacts
                .iter()
                .find(|c| {
                    c.username
                        .as_deref()
                        .is_some_and(|u| u.eq_ignore_ascii_case(username))
                })
                .map(|c| c.id)
                .ok_or_else(|| TgError::ContactNotFound(format!("@{username}")))
        }

        async fn find_group_by_name(&self, name: &str) -> Result<i64> {
            self.groups
                .iter()
                .find(|g| g.name.to_lowercase().contains(&name.to_lowercase()))
                .map(|g| g.id)
                .ok_or_else(|| TgError::ChatNotFound(name.to_string()))
        }

        async fn send_message(
            &self,
            chat_id: i64,
            text: &str,
            parse_mode: Option<ParseMode>,
            reply_to: Option<i64>,
        ) -> Result<SendResult> {
            self.sent
                .lock()
                .unwrap()
                .push((chat_id, text.to_string(), parse_mode));
            self.replies_sent.lock().unwrap().push(reply_to);
            Ok(SendResult::single(12345, chat_id).replying(reply_to))
        }

        /// A target is replyable exactly when `messages` holds it in that chat —
        /// so the same id in another chat is refused, as TDLib refuses it.
        async fn check_reply_target(&self, chat_id: i64, message_id: i64) -> Result<()> {
            self.reply_checks
                .lock()
                .unwrap()
                .push((chat_id, message_id));
            if self
                .messages
                .iter()
                .any(|m| m.chat_id == chat_id && m.id == message_id)
            {
                Ok(())
            } else {
                Err(TgError::Other(format!(
                    "send: reply_to message {message_id} is not accessible in chat {chat_id}: Message not found"
                )))
            }
        }

        async fn send_media_message(
            &self,
            chat_id: i64,
            caption: &str,
            parse_mode: Option<ParseMode>,
            files: &[MediaFile],
            reply_to: Option<i64>,
        ) -> Result<SendResult> {
            self.replies_sent.lock().unwrap().push(reply_to);
            self.media_sent.lock().unwrap().push((
                chat_id,
                caption.to_string(),
                parse_mode,
                files.to_vec(),
            ));
            // One confirmed element per file, ids ascending from the album's
            // first: the mock stands in for a clean send, which is the only
            // outcome that has no per-element caveat.
            Ok(SendResult {
                message_id: 54321,
                chat_id,
                reply_to_message_id: reply_to,
                elements: Some(MediaElements {
                    delivered: (0..files.len())
                        .map(|index| DeliveredElement {
                            index,
                            message_id: 54321 + index as i64,
                        })
                        .collect(),
                    ..Default::default()
                }),
            })
        }

        async fn get_messages(
            &self,
            chat_id: i64,
            limit: i32,
            until_message_id: Option<i64>,
        ) -> Result<Vec<MessageInfo>> {
            self.get_messages_call_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.inaccessible_chat_ids.contains(&chat_id) {
                return Err(TgError::ChatInaccessible(chat_id));
            }
            let msgs: Vec<_> = self
                .messages
                .iter()
                .filter(|m| {
                    if let Some(boundary) = until_message_id {
                        m.id >= boundary
                    } else {
                        true
                    }
                })
                .take(limit as usize)
                .cloned()
                .collect();
            if until_message_id.is_none()
                && !self.history_leaves_no_last_message
                && let Some(chat) = self.known_chats.lock().unwrap().get_mut(&chat_id)
                && chat.last_message_date.is_none()
            {
                chat.last_message_date = msgs.iter().map(|m| m.timestamp).max();
            }
            Ok(msgs)
        }

        async fn get_messages_after(
            &self,
            chat_id: i64,
            after_message_id: i64,
            limit: i32,
        ) -> Result<Vec<MessageInfo>> {
            self.get_messages_after_call_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.inaccessible_chat_ids.contains(&chat_id) {
                return Err(TgError::ChatInaccessible(chat_id));
            }
            let mut msgs: Vec<_> = self
                .messages
                .iter()
                .filter(|m| m.id > after_message_id)
                .cloned()
                .collect();
            msgs.sort_unstable_by_key(|m| m.id);
            msgs.truncate(limit.max(0) as usize);
            Ok(msgs)
        }

        /// A message is readable exactly when `messages` holds it in that
        /// chat. Its reactions are the ones `reactions` holds for it.
        async fn get_message(&self, chat_id: i64, message_id: i64) -> Result<MessageInfo> {
            self.get_message_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut message = self
                .messages
                .iter()
                .find(|m| m.chat_id == chat_id && m.id == message_id)
                .cloned()
                .ok_or_else(|| {
                    TgError::Other(format!(
                        "message {message_id} is not accessible in chat {chat_id}: Message not found"
                    ))
                })?;
            if let Some(reactions) = self.reactions.lock().unwrap().get(&(chat_id, message_id)) {
                message.reactions = reactions.clone();
            }
            Ok(message)
        }

        async fn get_available_reactions(
            &self,
            _chat_id: i64,
            _message_id: i64,
        ) -> Result<Vec<String>> {
            Ok(self.available_reactions.clone())
        }

        /// Refuses, as TDLib does, an emoji that is not byte for byte one of
        /// the offered ones. An account without Premium has one reaction per
        /// message, so another emoji replaces the one it had. Like TDLib, it
        /// changes its own copy first and then asks Telegram, and answers a
        /// reaction that copy already shows at once, asking nobody.
        async fn add_message_reaction(
            &self,
            chat_id: i64,
            message_id: i64,
            emoji: &str,
        ) -> Result<()> {
            self.reaction_calls
                .lock()
                .unwrap()
                .push(ReactionCall::Added(chat_id, message_id, emoji.to_string()));
            if let Some(reason) = &self.reaction_refusal {
                return Err(TgError::TdLib(reason.clone()));
            }
            if !self.available_reactions.iter().any(|e| e == emoji) {
                return Err(TgError::TdLib(
                    "The reaction isn't available for the message".to_string(),
                ));
            }
            if self.reactions_take_no_effect {
                return Ok(());
            }

            let shown = {
                let mut all = self.reactions.lock().unwrap();
                let list = all.entry((chat_id, message_id)).or_default();
                for other in list.iter_mut().filter(|r| r.chosen && r.emoji != emoji) {
                    other.chosen = false;
                    other.count -= 1;
                }
                list.retain(|r| r.count > 0);
                match list.iter_mut().find(|r| r.emoji == emoji) {
                    Some(same) if same.chosen => true,
                    Some(same) => {
                        same.chosen = true;
                        same.count += 1;
                        false
                    }
                    None => {
                        list.push(MessageReactionInfo {
                            emoji: emoji.to_string(),
                            count: 1,
                            chosen: true,
                            recent_senders: vec![],
                        });
                        false
                    }
                }
            };
            if shown {
                return Ok(());
            }
            self.ask_telegram(chat_id, message_id, ReactionChange::Add(emoji.to_string()))
                .await
        }

        async fn remove_message_reaction(
            &self,
            chat_id: i64,
            message_id: i64,
            emoji: &str,
        ) -> Result<()> {
            self.reaction_calls
                .lock()
                .unwrap()
                .push(ReactionCall::Removed(
                    chat_id,
                    message_id,
                    emoji.to_string(),
                ));
            if let Some(reason) = &self.reaction_refusal {
                return Err(TgError::TdLib(reason.clone()));
            }
            if self.reactions_take_no_effect {
                return Ok(());
            }

            let mut taken_back = false;
            if let Some(list) = self
                .reactions
                .lock()
                .unwrap()
                .get_mut(&(chat_id, message_id))
            {
                for own in list.iter_mut().filter(|r| r.chosen && r.emoji == emoji) {
                    own.chosen = false;
                    own.count -= 1;
                    taken_back = true;
                }
                list.retain(|r| r.count > 0);
            }
            if !taken_back {
                // TDLib answers ok, having done nothing, for a reaction its
                // copy does not show.
                return Ok(());
            }
            self.ask_telegram(
                chat_id,
                message_id,
                ReactionChange::Remove(emoji.to_string()),
            )
            .await
        }

        async fn earlier_reaction_change(
            &self,
            chat_id: i64,
            message_id: i64,
        ) -> Result<Option<Answered>> {
            self.reaction_changes.earlier(chat_id, message_id).await
        }

        async fn get_boundary_message_id(
            &self,
            _chat_id: i64,
            _timestamp: i32,
        ) -> Result<BoundaryResult> {
            self.get_boundary_call_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.boundary_result.clone())
        }

        async fn get_chat_presence(&self, chat_id: i64) -> Result<ChatPresence> {
            self.get_chat_presence_call_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.presence_error_chat_ids.contains(&chat_id) {
                return Err(TgError::TdLib("Chat not found".to_string()));
            }
            let mut answers = self.chat_presence.lock().unwrap();
            Ok(match answers.get_mut(&chat_id) {
                Some(queue) if queue.len() > 1 => queue.remove(0),
                Some(queue) if !queue.is_empty() => queue[0],
                _ => ChatPresence {
                    is_private: true,
                    in_chat_list: true,
                    last_message_date: Some(1_790_000_000),
                },
            })
        }

        async fn find_chat_presence(&self, chat_id: i64) -> Result<Option<ChatPresence>> {
            if let Some(reason) = &self.find_chat_error {
                return Err(TgError::TdLib(reason.clone()));
            }
            Ok(self.known_chats.lock().unwrap().get(&chat_id).copied())
        }

        async fn delete_chat_history(&self, chat_id: i64) -> Result<()> {
            self.deleted_chats.lock().unwrap().push(chat_id);
            if let Some(reason) = &self.delete_refusal {
                return Err(TgError::TdLib(reason.clone()));
            }
            if let Some(chat) = self.known_chats.lock().unwrap().get_mut(&chat_id) {
                chat.in_chat_list = false;
                chat.last_message_date = None;
            }
            if self.delete_unconfirmed {
                return Err(TgError::Other(
                    "Telegram has not confirmed it in time".to_string(),
                ));
            }
            Ok(())
        }

        async fn find_chat_standing(&self, chat_id: i64) -> Result<Option<ChatStanding>> {
            if let Some(reason) = &self.find_chat_error {
                return Err(TgError::TdLib(reason.clone()));
            }
            Ok(self.standings.lock().unwrap().get(&chat_id).copied())
        }

        async fn report_chat_spam(&self, chat_id: i64) -> Result<SpamReport> {
            self.reported_chats.lock().unwrap().push(chat_id);
            self.refuse_act()?;
            if self.report_offers_menu {
                return Ok(SpamReport::MenuOffered);
            }
            if let Some(chat) = self.standings.lock().unwrap().get_mut(&chat_id) {
                chat.can_report_spam = false;
            }
            Ok(SpamReport::Reported)
        }

        async fn set_message_sender_blocked(&self, sender_id: i64, blocked: bool) -> Result<()> {
            self.block_calls.lock().unwrap().push((sender_id, blocked));
            if !self.known_senders.contains(&sender_id) {
                return Err(TgError::TdLibRefused {
                    message: "Unknown user identifier specified".to_string(),
                    tdlib: TdLibError {
                        code: 400,
                        message: "Unknown user identifier specified".to_string(),
                    },
                });
            }
            self.refuse_act()?;
            if blocked
                && sender_id > 0
                && let Some(chat) = self.standings.lock().unwrap().get_mut(&sender_id)
            {
                chat.can_report_spam = false;
            }
            Ok(())
        }

        async fn leave_chat(&self, chat_id: i64) -> Result<()> {
            self.left_chats.lock().unwrap().push(chat_id);
            self.refuse_act()?;
            if let Some(chat) = self.standings.lock().unwrap().get_mut(&chat_id) {
                chat.is_member = false;
            }
            Ok(())
        }

        async fn download_message_media(
            &self,
            chat_id: i64,
            message_id: i64,
            options: DownloadOptions,
        ) -> Result<DownloadReport> {
            Ok(DownloadReport {
                chat_id,
                message_id,
                status: DownloadStatus::NoDownloadableMedia,
                output_dir: canonical_path_string(&options.output_dir),
                content_type: None,
                content: None,
                files: vec![],
            })
        }

        async fn get_me(&self) -> Result<crate::output::UserInfo> {
            if let Some(message) = &self.get_me_panics {
                panic!("{message}");
            }
            Ok(crate::output::UserInfo {
                id: 42,
                first_name: "John".to_string(),
                last_name: "Doe".to_string(),
                is_bot: Some(false),
                username: Some("johndoe".to_string()),
                phone: Some("+1234567890".to_string()),
            })
        }

        async fn get_user(&self, user_id: i64) -> Result<UserProfile> {
            if let Some(tdlib) = &self.user_refusal {
                return Err(TgError::TdLibRefused {
                    message: tdlib.message.clone(),
                    tdlib: tdlib.clone(),
                });
            }
            self.users
                .iter()
                .find(|u| u.id == user_id)
                .cloned()
                .ok_or_else(|| TgError::TdLibRefused {
                    message: "User not found".to_string(),
                    tdlib: TdLibError {
                        code: 400,
                        message: "User not found".to_string(),
                    },
                })
        }

        async fn mark_chat_as_read(&self, _chat_id: i64) -> Result<()> {
            Ok(())
        }

        async fn mark_chat_as_unread(&self, _chat_id: i64) -> Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod poll_source_tests {
    use super::*;
    use serde_json::json;

    fn location(live_period: i32) -> tdlib_rs::enums::MessageContent {
        serde_json::from_value(json!({
            "@type": "messageLocation",
            "location": {"@type": "location", "latitude": 45.46, "longitude": 9.19, "horizontal_accuracy": 0.0},
            "live_period": live_period,
            "expires_in": 0,
            "heading": 0,
            "proximity_alert_radius": 0,
        }))
        .expect("fixture is a valid messageLocation")
    }

    #[test]
    fn a_live_location_is_one_ended_or_not_and_a_plain_location_is_none() {
        assert!(is_live_location(&location(900)));
        assert!(is_live_location(&location(0x7FFF_FFFF)));
        assert!(!is_live_location(&location(0)));
        let text: tdlib_rs::enums::MessageContent = serde_json::from_value(json!({
            "@type": "messageText",
            "text": {"@type": "formattedText", "text": "Ciao", "entities": []},
        }))
        .unwrap();
        assert!(!is_live_location(&text));
    }

    #[test]
    fn the_poll_reports_messages_as_seen_in_a_notification_and_never_forces_a_read() {
        let (source, force_read) = poll_view_source();
        assert!(!force_read);
        assert_eq!(
            serde_json::to_value(source.expect("an explicit source, never TDLib's default"))
                .unwrap(),
            json!({"@type": "messageSourceNotification"})
        );
    }

    #[test]
    fn a_chat_takes_reactions_unless_its_list_is_empty() {
        let all: tdlib_rs::enums::ChatAvailableReactions = serde_json::from_value(
            json!({"@type": "chatAvailableReactionsAll", "max_reaction_count": 1}),
        )
        .unwrap();
        assert!(reactions_allowed(&all));
        let some: tdlib_rs::enums::ChatAvailableReactions = serde_json::from_value(json!({
            "@type": "chatAvailableReactionsSome",
            "reactions": [{"@type": "reactionTypeEmoji", "emoji": "👍"}],
            "max_reaction_count": 1,
        }))
        .unwrap();
        assert!(reactions_allowed(&some));
        let none: tdlib_rs::enums::ChatAvailableReactions = serde_json::from_value(json!({
            "@type": "chatAvailableReactionsSome",
            "reactions": [],
            "max_reaction_count": 1,
        }))
        .unwrap();
        assert!(!reactions_allowed(&none));
    }

    #[test]
    fn a_message_holds_reactions_only_with_at_least_one() {
        assert!(!holds_reactions(None));
        let views_only: tdlib_rs::types::MessageInteractionInfo = serde_json::from_value(json!({
            "@type": "messageInteractionInfo", "view_count": 12, "forward_count": 0,
        }))
        .unwrap();
        assert!(!holds_reactions(Some(&views_only)));
        let reactions = |list: serde_json::Value| -> tdlib_rs::types::MessageInteractionInfo {
            serde_json::from_value(json!({
                "@type": "messageInteractionInfo", "view_count": 0, "forward_count": 0,
                "reactions": {"@type": "messageReactions", "reactions": list, "are_tags": false,
                              "paid_reactors": [], "can_get_added_reactions": true},
            }))
            .unwrap()
        };
        assert!(!holds_reactions(Some(&reactions(json!([])))));
        assert!(holds_reactions(Some(&reactions(json!([{
            "@type": "messageReaction",
            "type": {"@type": "reactionTypeEmoji", "emoji": "👍"},
            "total_count": 1, "is_chosen": false, "recent_sender_ids": [],
        }])))));
    }
}

#[cfg(test)]
mod reply_tests {
    use super::*;

    const CHAT: i64 = -1_001_666_847_309;

    fn reply_in(chat_id: i64, message_id: i64) -> tdlib_rs::enums::MessageReplyTo {
        tdlib_rs::enums::MessageReplyTo::Message(tdlib_rs::types::MessageReplyToMessage {
            chat_id,
            message_id,
            ..Default::default()
        })
    }

    #[test]
    fn a_same_chat_reply_names_the_replied_message() {
        assert_eq!(
            reply_in_chat(CHAT, Some(&reply_in(CHAT, 89_495_961_500))),
            Some(89_495_961_500)
        );
    }

    #[test]
    fn a_message_that_replies_to_nothing_has_no_reply_target() {
        assert_eq!(reply_in_chat(CHAT, None), None);
    }

    #[test]
    fn a_cross_chat_reply_has_no_reply_target_in_this_chat() {
        // A reply to a message in ANOTHER chat (the Replies chat, a quote from
        // elsewhere): its id means nothing in this chat, and a consumer keying
        // messages on (chat_id, message_id) would thread it onto whatever message
        // of this chat happens to share the number.
        assert_eq!(
            reply_in_chat(CHAT, Some(&reply_in(-1_001_000_000_001, 42))),
            None
        );
    }

    #[test]
    fn a_reply_into_an_unknown_chat_has_no_reply_target() {
        // TDLib reports both ids as 0 when the replied message's chat is unknown.
        assert_eq!(reply_in_chat(CHAT, Some(&reply_in(0, 0))), None);
    }

    #[test]
    fn a_story_reply_has_no_reply_target() {
        let story = tdlib_rs::enums::MessageReplyTo::Story(tdlib_rs::types::MessageReplyToStory {
            story_poster_chat_id: CHAT,
            story_id: 7,
        });
        assert_eq!(reply_in_chat(CHAT, Some(&story)), None);
    }

    #[test]
    fn reply_target_is_the_same_chat_form_or_nothing() {
        assert!(reply_target(None).is_none());
        match reply_target(Some(37 << 20)) {
            Some(tdlib_rs::enums::InputMessageReplyTo::Message(m)) => {
                assert_eq!(m.message_id, 37 << 20);
                assert!(m.quote.is_none());
                assert_eq!(m.checklist_task_id, 0);
            }
            other => panic!("expected a same-chat message reply, got {other:?}"),
        }
    }

    #[test]
    fn a_reply_is_confirmed_only_when_tdlib_attached_the_one_asked_for() {
        let asked = Some(37 << 20);
        assert_eq!(
            confirmed_reply_to(CHAT, Some(&reply_in(CHAT, 37 << 20)), asked),
            Some(37 << 20)
        );
        // TDLib's answer to a target it cannot honour is an UNTHREADED message:
        // that must read as "not confirmed", never as the reply that was asked for.
        assert_eq!(confirmed_reply_to(CHAT, None, asked), None);
        assert_eq!(
            confirmed_reply_to(CHAT, Some(&reply_in(CHAT, 38 << 20)), asked),
            None
        );
        // The asked id is one in the destination chat; the same number in another
        // chat is another message (`reply_in_chat`).
        assert_eq!(
            confirmed_reply_to(CHAT, Some(&reply_in(-1_001_000_000_001, 37 << 20)), asked),
            None
        );
        // An ordinary send confirms nothing, whatever the message carries.
        assert_eq!(
            confirmed_reply_to(CHAT, Some(&reply_in(CHAT, 37 << 20)), None),
            None
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use tempfile::tempdir;

    fn formatted(text: &str) -> tdlib_rs::types::FormattedText {
        tdlib_rs::types::FormattedText {
            text: text.to_string(),
            entities: vec![],
        }
    }

    fn file(id: i32, path: &str) -> tdlib_rs::types::File {
        tdlib_rs::types::File {
            id,
            size: 1234,
            expected_size: 1234,
            local: tdlib_rs::types::LocalFile {
                path: path.to_string(),
                can_be_downloaded: true,
                is_downloading_completed: !path.is_empty(),
                ..Default::default()
            },
            remote: tdlib_rs::types::RemoteFile {
                id: format!("remote-{id}"),
                unique_id: format!("unique-{id}"),
                is_uploading_active: false,
                is_uploading_completed: true,
                uploaded_size: 1234,
            },
        }
    }

    #[test]
    fn only_a_private_chat_in_no_list_without_a_last_message_looks_deleted() {
        let looks_deleted = |is_private, in_chat_list, has_last_message: bool| {
            ChatPresence {
                is_private,
                in_chat_list,
                last_message_date: has_last_message.then_some(1_790_000_000),
            }
            .looks_deleted()
        };
        assert!(looks_deleted(true, false, false));
        assert!(
            !looks_deleted(false, false, false),
            "a group is never deleted"
        );
        assert!(
            !looks_deleted(true, true, false),
            "a listed chat still exists"
        );
        assert!(
            !looks_deleted(true, false, true),
            "a chat with a message still exists"
        );
    }

    #[test]
    fn tdlib_parse_mode_html_is_unit_variant() {
        assert_eq!(
            tdlib_parse_mode(ParseMode::Html),
            tdlib_rs::enums::TextParseMode::Html
        );
    }

    #[test]
    fn tdlib_parse_mode_markdown_is_version_2() {
        // Versions 0 and 1 are the legacy, laxer "Markdown" mode. Picking one by
        // mistake parses the body under the wrong rules with no error anywhere,
        // so the version number is pinned rather than merely the variant.
        assert_eq!(
            tdlib_parse_mode(ParseMode::MarkdownV2),
            tdlib_rs::enums::TextParseMode::Markdown(tdlib_rs::types::TextParseModeMarkdown {
                version: 2
            })
        );
    }

    #[test]
    fn bot_marker_comes_from_the_user_type_only() {
        use tdlib_rs::enums::UserType;

        assert!(user_type_is_bot(&UserType::Bot(
            tdlib_rs::types::UserTypeBot::default()
        )));
        assert!(!user_type_is_bot(&UserType::Regular));
        // A deleted bot is reported as deleted, not as a bot.
        assert!(!user_type_is_bot(&UserType::Deleted));
        assert!(!user_type_is_bot(&UserType::Unknown));
    }

    #[test]
    fn only_a_supergroup_with_is_channel_is_a_channel() {
        use tdlib_rs::enums::ChatType;
        use tdlib_rs::types::{
            ChatTypeBasicGroup, ChatTypePrivate, ChatTypeSecret, ChatTypeSupergroup,
        };

        let supergroup = |is_channel| {
            ChatType::Supergroup(ChatTypeSupergroup {
                supergroup_id: 1234567890,
                is_channel,
            })
        };
        assert_eq!(chat_type_kind(&supergroup(true)), ChatTypeKind::Channel);
        // A forum and a broadcast group are supergroups without the flag.
        assert_eq!(chat_type_kind(&supergroup(false)), ChatTypeKind::Supergroup);
        assert_eq!(
            chat_type_kind(&ChatType::BasicGroup(ChatTypeBasicGroup::default())),
            ChatTypeKind::BasicGroup
        );
        assert_eq!(
            chat_type_kind(&ChatType::Private(ChatTypePrivate::default())),
            ChatTypeKind::Private
        );
        assert_eq!(
            chat_type_kind(&ChatType::Secret(ChatTypeSecret::default())),
            ChatTypeKind::Other
        );
    }

    #[test]
    fn extract_audio_message_metadata() {
        let content =
            tdlib_rs::enums::MessageContent::MessageAudio(tdlib_rs::types::MessageAudio {
                audio: tdlib_rs::types::Audio {
                    duration: 90,
                    title: "Song".to_string(),
                    performer: "Artist".to_string(),
                    file_name: "track.mp3".to_string(),
                    mime_type: "audio/mpeg".to_string(),
                    album_cover_minithumbnail: None,
                    album_cover_thumbnail: None,
                    external_album_covers: vec![],
                    audio: file(1, "/tmp/track.mp3"),
                },
                caption: formatted("audio caption"),
            });

        let extracted = extract_message_data(&content);
        assert_eq!(extracted.content_type.as_deref(), Some("audio"));
        assert!(extracted.is_downloadable);
        assert_eq!(extracted.download_files.len(), 1);
        assert!(extracted.text.starts_with("[Audio:"));
        assert!(extracted.text.ends_with(']'));
        assert_ne!(extracted.text, "[Media]");
    }

    #[test]
    fn extract_voice_message_metadata() {
        let content =
            tdlib_rs::enums::MessageContent::MessageVoiceNote(tdlib_rs::types::MessageVoiceNote {
                voice_note: tdlib_rs::types::VoiceNote {
                    duration: 45,
                    waveform: String::new(),
                    mime_type: "audio/ogg".to_string(),
                    speech_recognition_result: None,
                    voice: file(2, "/tmp/voice.ogg"),
                },
                caption: formatted("voice caption"),
                is_listened: false,
            });

        let extracted = extract_message_data(&content);
        assert_eq!(extracted.content_type.as_deref(), Some("voice"));
        assert!(extracted.is_downloadable);
        assert_eq!(extracted.download_files.len(), 1);
        assert_ne!(extracted.text, "[Media]");
    }

    #[test]
    fn extract_animation_message_metadata() {
        let content =
            tdlib_rs::enums::MessageContent::MessageAnimation(tdlib_rs::types::MessageAnimation {
                animation: tdlib_rs::types::Animation {
                    duration: 12,
                    width: 640,
                    height: 480,
                    file_name: "anim.mp4".to_string(),
                    mime_type: "video/mp4".to_string(),
                    has_stickers: false,
                    minithumbnail: None,
                    thumbnail: None,
                    animation: file(3, "/tmp/anim.mp4"),
                },
                caption: formatted(""),
                has_spoiler: false,
                is_secret: false,
                show_caption_above_media: false,
            });

        let extracted = extract_message_data(&content);
        assert_eq!(extracted.content_type.as_deref(), Some("animation"));
        assert!(extracted.is_downloadable);
        assert!(extracted.text.contains("640x480"));
        assert!(extracted.text.starts_with("[Animation:"));
        assert!(extracted.text.ends_with(']'));
        assert_ne!(extracted.text, "[Media]");
    }

    // A caption takes the measures' place in the text, as a photo's and a
    // video's always did: the text is what a consumer stores as the message's
    // body, and the details alone kept these three captions until 0.14.0.
    // `non_empty` decides what counts as a caption.
    fn animation(caption: &str) -> tdlib_rs::enums::MessageContent {
        tdlib_rs::enums::MessageContent::MessageAnimation(tdlib_rs::types::MessageAnimation {
            animation: tdlib_rs::types::Animation {
                duration: 3,
                width: 320,
                height: 240,
                file_name: "loop.mp4".to_string(),
                mime_type: "video/mp4".to_string(),
                has_stickers: false,
                minithumbnail: None,
                thumbnail: None,
                animation: file(3, "/tmp/loop.mp4"),
            },
            caption: formatted(caption),
            has_spoiler: false,
            is_secret: false,
            show_caption_above_media: false,
        })
    }

    fn audio(caption: &str) -> tdlib_rs::enums::MessageContent {
        tdlib_rs::enums::MessageContent::MessageAudio(tdlib_rs::types::MessageAudio {
            audio: tdlib_rs::types::Audio {
                duration: 65,
                title: "Morning Rehearsal".to_string(),
                performer: "Ensemble Lontano".to_string(),
                file_name: "rehearsal.mp3".to_string(),
                mime_type: "audio/mpeg".to_string(),
                album_cover_minithumbnail: None,
                album_cover_thumbnail: None,
                external_album_covers: vec![],
                audio: file(1, "/tmp/rehearsal.mp3"),
            },
            caption: formatted(caption),
        })
    }

    fn voice(caption: &str) -> tdlib_rs::enums::MessageContent {
        tdlib_rs::enums::MessageContent::MessageVoiceNote(tdlib_rs::types::MessageVoiceNote {
            voice_note: tdlib_rs::types::VoiceNote {
                duration: 42,
                waveform: String::new(),
                mime_type: "audio/ogg".to_string(),
                speech_recognition_result: None,
                voice: file(2, "/tmp/voice.ogg"),
            },
            caption: formatted(caption),
            is_listened: false,
        })
    }

    #[test]
    fn an_animations_text_is_its_caption_else_its_measures() {
        let captioned = extract_message_data(&animation("Ci vediamo alle otto"));
        assert_eq!(captioned.text, "[Animation: Ci vediamo alle otto]");
        assert_eq!(captioned.content_type.as_deref(), Some("animation"));
        match captioned.content {
            Some(MessageContentDetails::Animation {
                width,
                height,
                duration_seconds,
                caption,
                ..
            }) => {
                assert_eq!((width, height, duration_seconds), (320, 240, 3));
                assert_eq!(caption.as_deref(), Some("Ci vediamo alle otto"));
            }
            other => panic!("expected Animation details, got {other:?}"),
        }

        assert_eq!(
            extract_message_data(&animation("")).text,
            "[Animation: 320x240 0:03]"
        );
        assert_eq!(
            extract_message_data(&animation(" \n\t")).text,
            "[Animation: 320x240 0:03]",
            "a caption of whitespace alone is no caption"
        );
    }

    #[test]
    fn an_audios_text_is_its_caption_else_its_title_and_length() {
        let captioned = extract_message_data(&audio("The second take, with the cello"));
        assert_eq!(captioned.text, "[Audio: The second take, with the cello]");
        assert_eq!(captioned.content_type.as_deref(), Some("audio"));
        match captioned.content {
            Some(MessageContentDetails::Audio {
                title,
                duration_seconds,
                caption,
                file_name,
                ..
            }) => {
                assert_eq!(title.as_deref(), Some("Morning Rehearsal"));
                assert_eq!(duration_seconds, 65);
                assert_eq!(caption.as_deref(), Some("The second take, with the cello"));
                assert_eq!(file_name.as_deref(), Some("rehearsal.mp3"));
            }
            other => panic!("expected Audio details, got {other:?}"),
        }

        assert_eq!(
            extract_message_data(&audio("")).text,
            "[Audio: Morning Rehearsal (1:05)]"
        );
        assert_eq!(
            extract_message_data(&audio("   ")).text,
            "[Audio: Morning Rehearsal (1:05)]",
            "a caption of whitespace alone is no caption"
        );
    }

    #[test]
    fn a_voice_notes_text_is_its_caption_else_its_length() {
        let captioned = extract_message_data(&voice("Listen before Friday"));
        assert_eq!(captioned.text, "[Voice: Listen before Friday]");
        assert_eq!(captioned.content_type.as_deref(), Some("voice"));
        match captioned.content {
            Some(MessageContentDetails::Voice {
                duration_seconds,
                caption,
                ..
            }) => {
                assert_eq!(duration_seconds, 42);
                assert_eq!(caption.as_deref(), Some("Listen before Friday"));
            }
            other => panic!("expected Voice details, got {other:?}"),
        }

        assert_eq!(extract_message_data(&voice("")).text, "[Voice: 0:42]");
        assert_eq!(
            extract_message_data(&voice("\n")).text,
            "[Voice: 0:42]",
            "a caption of whitespace alone is no caption"
        );
    }

    fn paid_media(caption: &str) -> tdlib_rs::enums::MessageContent {
        tdlib_rs::enums::MessageContent::MessagePaidMedia(tdlib_rs::types::MessagePaidMedia {
            star_count: 25,
            media: vec![],
            caption: formatted(caption),
            show_caption_above_media: false,
        })
    }

    // The marks of the one writer (docs/architecture/messages.md, *A message's `text`*).

    fn bold_over(text: &str, word: &str) -> tdlib_rs::types::FormattedText {
        let start = text.find(word).expect("word in text");
        let offset = text[..start].encode_utf16().count() as i32;
        tdlib_rs::types::FormattedText {
            text: text.to_string(),
            entities: vec![tdlib_rs::types::TextEntity {
                offset,
                length: word.encode_utf16().count() as i32,
                r#type: tdlib_rs::enums::TextEntityType::Bold,
            }],
        }
    }

    fn assert_one_bold(extracted: &ExtractedMessageData, prefix: &str, word: &str) {
        assert_eq!(extracted.marks.len(), 1, "text: {}", extracted.text);
        let mark = &extracted.marks[0];
        assert_eq!(mark.kind, crate::output::MarkKind::Bold);
        assert_eq!(&extracted.text[mark.at..mark.at + mark.len], word);
        assert!(mark.at >= prefix.len());
        assert!(extracted.text.starts_with(prefix));
    }

    #[test]
    fn a_texts_marks_are_written_beside_it() {
        use tdlib_rs::enums::MessageContent;
        let content = MessageContent::MessageText(tdlib_rs::types::MessageText {
            text: bold_over("See you Saturday", "Saturday"),
            link_preview: None,
            link_preview_options: None,
        });
        let extracted = extract_message_data(&content);
        assert_eq!(extracted.text, "See you Saturday");
        assert_eq!(
            serde_json::to_string(&extracted.marks).unwrap(),
            r#"[{"k":"bold","at":8,"len":8}]"#
        );
    }

    #[test]
    fn a_captions_marks_shift_by_its_bracket() {
        use tdlib_rs::enums::MessageContent as C;
        let caption = || bold_over("Ciao à tutti 🙂 domani", "domani");
        let with_caption = |mut content: C| {
            match &mut content {
                C::MessageAudio(m) => m.caption = caption(),
                C::MessageVoiceNote(m) => m.caption = caption(),
                C::MessageAnimation(m) => m.caption = caption(),
                C::MessagePaidMedia(m) => m.caption = caption(),
                other => panic!("no caption to set on {other:?}"),
            }
            content
        };
        let cases: Vec<(C, &str)> = vec![
            (
                C::MessagePhoto(tdlib_rs::types::MessagePhoto {
                    caption: caption(),
                    ..Default::default()
                }),
                "[Photo: ",
            ),
            (
                C::MessageVideo(tdlib_rs::types::MessageVideo {
                    video: tdlib_rs::types::Video {
                        duration: 14,
                        width: 1280,
                        height: 720,
                        file_name: String::new(),
                        mime_type: "video/mp4".to_string(),
                        has_stickers: false,
                        supports_streaming: true,
                        minithumbnail: None,
                        thumbnail: None,
                        video: file(3, "/tmp/clip.mp4"),
                    },
                    alternative_videos: vec![],
                    storyboards: vec![],
                    cover: None,
                    start_timestamp: 0,
                    caption: caption(),
                    show_caption_above_media: false,
                    has_spoiler: false,
                    is_secret: false,
                }),
                "[Video: ",
            ),
            (
                C::MessageDocument(tdlib_rs::types::MessageDocument {
                    document: tdlib_rs::types::Document {
                        file_name: "plan.pdf".to_string(),
                        mime_type: "application/pdf".to_string(),
                        minithumbnail: None,
                        thumbnail: None,
                        document: file(4, "/tmp/plan.pdf"),
                    },
                    caption: caption(),
                }),
                "[Document: ",
            ),
            (with_caption(audio("x")), "[Audio: "),
            (with_caption(voice("x")), "[Voice: "),
            (with_caption(animation("x")), "[Animation: "),
            (with_caption(paid_media("x")), "[Paid media: "),
        ];
        for (content, prefix) in cases {
            assert_one_bold(&extract_message_data(&content), prefix, "domani");
        }
    }

    #[test]
    fn a_blank_caption_has_no_marks() {
        let blank = tdlib_rs::types::FormattedText {
            text: " \n".to_string(),
            entities: vec![tdlib_rs::types::TextEntity {
                offset: 0,
                length: 1,
                r#type: tdlib_rs::enums::TextEntityType::Bold,
            }],
        };
        let mut content = voice("");
        if let tdlib_rs::enums::MessageContent::MessageVoiceNote(v) = &mut content {
            v.caption = blank;
        }
        let extracted = extract_message_data(&content);
        assert_eq!(extracted.text, "[Voice: 0:42]");
        assert!(extracted.marks.is_empty());
    }

    #[test]
    fn paid_medias_text_is_its_caption_else_its_price() {
        let captioned = extract_message_data(&paid_media("The whole set from Saturday"));
        assert_eq!(captioned.text, "[Paid media: The whole set from Saturday]");
        assert_eq!(captioned.content_type.as_deref(), Some("paid_media"));
        assert!(!captioned.is_downloadable);
        match captioned.content {
            Some(MessageContentDetails::PaidMedia {
                star_count,
                caption,
            }) => {
                assert_eq!(star_count, 25);
                assert_eq!(caption.as_deref(), Some("The whole set from Saturday"));
            }
            other => panic!("expected PaidMedia details, got {other:?}"),
        }

        assert_eq!(
            extract_message_data(&paid_media("")).text,
            "[Paid media: 25 stars]"
        );
        let blank = extract_message_data(&paid_media(" \n"));
        assert_eq!(
            blank.text, "[Paid media: 25 stars]",
            "a caption of whitespace alone is no caption"
        );
        match blank.content {
            Some(MessageContentDetails::PaidMedia { caption, .. }) => assert_eq!(caption, None),
            other => panic!("expected PaidMedia details, got {other:?}"),
        }
    }

    #[test]
    fn extract_animated_emoji_message_metadata() {
        let sticker = tdlib_rs::types::Sticker {
            id: 10,
            set_id: 20,
            width: 128,
            height: 128,
            emoji: "😀".to_string(),
            format: tdlib_rs::enums::StickerFormat::Webp,
            full_type: tdlib_rs::enums::StickerFullType::CustomEmoji(
                tdlib_rs::types::StickerFullTypeCustomEmoji {
                    custom_emoji_id: 123456789,
                    needs_repainting: false,
                },
            ),
            thumbnail: None,
            sticker: file(6, "/tmp/emoji.webp"),
        };
        let content = tdlib_rs::enums::MessageContent::MessageAnimatedEmoji(
            tdlib_rs::types::MessageAnimatedEmoji {
                animated_emoji: tdlib_rs::types::AnimatedEmoji {
                    sticker: Some(sticker),
                    sticker_width: 128,
                    sticker_height: 128,
                    fitzpatrick_type: 0,
                    sound: Some(file(7, "/tmp/emoji.ogg")),
                },
                emoji: "😀".to_string(),
            },
        );

        let extracted = extract_message_data(&content);
        assert_eq!(extracted.content_type.as_deref(), Some("emoji"));
        assert!(extracted.is_downloadable);
        assert_eq!(extracted.download_files.len(), 2);
        assert!(extracted.text.starts_with("[Emoji:"));
        assert!(extracted.text.ends_with(']'));
        assert_ne!(extracted.text, "[Unsupported]");
    }

    #[test]
    fn extract_location_contact_and_poll_metadata() {
        let location =
            tdlib_rs::enums::MessageContent::MessageLocation(tdlib_rs::types::MessageLocation {
                location: tdlib_rs::types::Location {
                    latitude: 37.7749,
                    longitude: -122.4194,
                    horizontal_accuracy: 10.0,
                },
                live_period: 0,
                expires_in: 0,
                heading: 0,
                proximity_alert_radius: 0,
            });
        let location_extracted = extract_message_data(&location);
        assert_eq!(location_extracted.content_type.as_deref(), Some("location"));
        assert!(!location_extracted.is_downloadable);
        assert!(location_extracted.download_files.is_empty());

        let contact =
            tdlib_rs::enums::MessageContent::MessageContact(tdlib_rs::types::MessageContact {
                contact: tdlib_rs::types::Contact {
                    phone_number: "+15555550123".to_string(),
                    first_name: "Jane".to_string(),
                    last_name: "Doe".to_string(),
                    vcard: String::new(),
                    user_id: 99,
                },
            });
        let contact_extracted = extract_message_data(&contact);
        assert_eq!(contact_extracted.content_type.as_deref(), Some("contact"));
        assert!(!contact_extracted.is_downloadable);

        let poll = tdlib_rs::enums::MessageContent::MessagePoll(tdlib_rs::types::MessagePoll {
            poll: tdlib_rs::types::Poll {
                id: 1,
                question: formatted("Best option?"),
                options: vec![tdlib_rs::types::PollOption {
                    text: formatted("A"),
                    voter_count: 1,
                    vote_percentage: 100,
                    is_chosen: true,
                    is_being_chosen: false,
                }],
                total_voter_count: 1,
                recent_voter_ids: vec![],
                is_anonymous: true,
                r#type: tdlib_rs::enums::PollType::Regular(tdlib_rs::types::PollTypeRegular {
                    allow_multiple_answers: false,
                }),
                open_period: 0,
                close_date: 0,
                is_closed: false,
            },
        });
        let poll_extracted = extract_message_data(&poll);
        assert_eq!(poll_extracted.content_type.as_deref(), Some("poll"));
        assert!(!poll_extracted.is_downloadable);
        assert!(poll_extracted.text.starts_with("[Poll:"));
        assert!(poll_extracted.text.ends_with(']'));
    }

    /// A poll of `options` (text, voters) as TDLib holds it.
    fn poll_of(
        options: &[(&str, i32)],
        total: i32,
        is_closed: bool,
    ) -> tdlib_rs::enums::MessageContent {
        tdlib_rs::enums::MessageContent::MessagePoll(tdlib_rs::types::MessagePoll {
            poll: tdlib_rs::types::Poll {
                id: 7,
                question: formatted("Where do we eat on Friday?"),
                options: options
                    .iter()
                    .map(|(text, voters)| tdlib_rs::types::PollOption {
                        text: formatted(text),
                        voter_count: *voters,
                        vote_percentage: 0,
                        is_chosen: false,
                        is_being_chosen: false,
                    })
                    .collect(),
                total_voter_count: total,
                recent_voter_ids: vec![],
                is_anonymous: false,
                r#type: tdlib_rs::enums::PollType::Quiz(tdlib_rs::types::PollTypeQuiz {
                    correct_option_id: 0,
                    explanation: formatted(""),
                }),
                open_period: 0,
                close_date: 0,
                is_closed,
            },
        })
    }

    #[test]
    fn a_poll_lists_each_option_with_its_voters_in_telegrams_order() {
        let extracted = extract_message_data(&poll_of(
            &[
                ("Trattoria Sole", 5),
                ("Sushi Bar", 0),
                ("Pizzeria Nord", 3),
            ],
            8,
            true,
        ));

        let json = serde_json::to_value(&extracted.content).unwrap();
        assert_eq!(json["kind"], "poll");
        assert_eq!(
            json["options"],
            serde_json::json!([
                {"text": "Trattoria Sole", "voter_count": 5},
                {"text": "Sushi Bar", "voter_count": 0},
                {"text": "Pizzeria Nord", "voter_count": 3},
            ])
        );
        assert_eq!(json["option_count"], 3);
        assert_eq!(json["total_voter_count"], 8);
        assert_eq!(json["is_closed"], true);
        assert_eq!(json["poll_type"], "quiz");
        // The text is the question alone, as before: the options stay out of it.
        assert_eq!(extracted.text, "[Poll: Where do we eat on Friday?]");
    }

    #[test]
    fn a_message_in_an_album_names_it_and_one_in_none_names_nothing() {
        assert_eq!(
            album_of(13_782_915_562_416_839),
            Some(13_782_915_562_416_839)
        );
        assert_eq!(album_of(0), None);
    }

    /// `getUser` as a shared contact's usernames see it: the users it knows,
    /// every call counted. A user it does not know fails as TDLib does.
    struct StubUsers {
        known: Vec<(i64, Vec<String>)>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl StubUsers {
        fn new(known: Vec<(i64, Vec<String>)>) -> Self {
            Self {
                known,
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl UserUsernames for StubUsers {
        async fn active_usernames(&self, user_id: i64) -> Result<Vec<String>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.known
                .iter()
                .find(|(id, _)| *id == user_id)
                .map(|(_, usernames)| usernames.clone())
                .ok_or_else(|| TgError::TdLib("User not found".to_string()))
        }
    }

    fn shared_contact(user_id: i64) -> tdlib_rs::enums::MessageContent {
        tdlib_rs::enums::MessageContent::MessageContact(tdlib_rs::types::MessageContact {
            contact: tdlib_rs::types::Contact {
                phone_number: "+15555550147".to_string(),
                first_name: "Olga".to_string(),
                last_name: "Marsh".to_string(),
                vcard: String::new(),
                user_id,
            },
        })
    }

    fn contact_usernames(content: &Option<MessageContentDetails>) -> &[String] {
        match content {
            Some(MessageContentDetails::Contact { usernames, .. }) => usernames,
            other => panic!("not a contact: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_shared_contact_carries_its_users_active_usernames_in_order() {
        let users = StubUsers::new(vec![(
            777000123,
            vec!["olga_marsh".to_string(), "olga_m".to_string()],
        )]);
        let mut extracted = extract_message_data(&shared_contact(777000123));

        add_contact_usernames(&users, -1001666847309, 4242, &mut extracted.content)
            .await
            .unwrap();

        assert_eq!(
            contact_usernames(&extracted.content),
            ["olga_marsh", "olga_m"]
        );
        let json = serde_json::to_string(&extracted.content).unwrap();
        assert!(
            json.contains(r#""usernames":["olga_marsh","olga_m"]"#),
            "{json}"
        );
        // The text is the card's, as before: usernames stay out of it.
        assert_eq!(extracted.text, "[Contact: Olga Marsh (+15555550147)]");
    }

    #[tokio::test]
    async fn a_shared_contact_without_a_user_asks_tdlib_nothing() {
        let users = StubUsers::new(vec![]);
        let mut extracted = extract_message_data(&shared_contact(0));

        add_contact_usernames(&users, -1001666847309, 4242, &mut extracted.content)
            .await
            .unwrap();

        assert_eq!(users.calls(), 0);
        let json = serde_json::to_value(&extracted.content).unwrap();
        assert_eq!(json["kind"], "contact");
        assert!(json.get("usernames").is_none(), "{json}");
    }

    #[tokio::test]
    async fn content_other_than_a_shared_contact_asks_tdlib_nothing() {
        let users = StubUsers::new(vec![]);
        let mut extracted = extract_message_data(&tdlib_rs::enums::MessageContent::MessageText(
            tdlib_rs::types::MessageText {
                text: formatted("@olga_marsh"),
                link_preview: None,
                link_preview_options: None,
            },
        ));

        add_contact_usernames(&users, -1001666847309, 4242, &mut extracted.content)
            .await
            .unwrap();

        assert_eq!(users.calls(), 0);
    }

    #[tokio::test]
    async fn a_user_tdlib_does_not_know_leaves_the_card_without_usernames() {
        let users = StubUsers::new(vec![]);
        let mut extracted = extract_message_data(&shared_contact(777000123));

        let warning = add_contact_usernames(&users, -1001666847309, 4242, &mut extracted.content)
            .await
            .unwrap_err()
            .to_string();

        assert!(contact_usernames(&extracted.content).is_empty());
        match &extracted.content {
            Some(MessageContentDetails::Contact {
                phone_number,
                first_name,
                user_id,
                ..
            }) => {
                assert_eq!(phone_number, "+15555550147");
                assert_eq!(first_name, "Olga");
                assert_eq!(*user_id, 777000123);
            }
            other => panic!("not a contact: {other:?}"),
        }
        assert!(warning.contains("-1001666847309"), "{warning}");
        assert!(warning.contains("4242"), "{warning}");
        assert!(warning.contains("User not found"), "{warning}");
        for private in ["Olga", "Marsh", "+15555550147", "5555550147"] {
            assert!(!warning.contains(private), "{private} in {warning}");
        }
    }

    #[test]
    fn extract_photo_uses_best_variant_for_download() {
        let content =
            tdlib_rs::enums::MessageContent::MessagePhoto(tdlib_rs::types::MessagePhoto {
                photo: tdlib_rs::types::Photo {
                    has_stickers: false,
                    minithumbnail: None,
                    sizes: vec![
                        tdlib_rs::types::PhotoSize {
                            r#type: "s".to_string(),
                            photo: file(10, "/tmp/s.jpg"),
                            width: 320,
                            height: 240,
                            progressive_sizes: vec![],
                        },
                        tdlib_rs::types::PhotoSize {
                            r#type: "x".to_string(),
                            photo: file(11, "/tmp/x.jpg"),
                            width: 1920,
                            height: 1080,
                            progressive_sizes: vec![],
                        },
                    ],
                },
                caption: formatted(""),
                has_spoiler: false,
                is_secret: false,
                show_caption_above_media: false,
            });

        let extracted = extract_message_data(&content);
        assert_eq!(extracted.download_files.len(), 1);
        assert_eq!(extracted.download_files[0].file_id, 11);
        assert!(extracted.text.starts_with("[Photo:"));
        assert!(extracted.text.ends_with(']'));
    }

    #[test]
    fn extract_unsupported_message_sets_content_type_and_tdlib_type() {
        use tdlib_rs::enums::MessageContent;

        // MessageUnsupported is a unit variant (no inner data)
        let content = MessageContent::MessageUnsupported;
        let extracted = extract_message_data(&content);
        assert_eq!(extracted.text, "[Unsupported]");
        assert_eq!(extracted.content_type.as_deref(), Some("unsupported"));
        assert!(!extracted.is_downloadable);
        if let Some(MessageContentDetails::Unsupported { tdlib_type }) = &extracted.content {
            assert_eq!(tdlib_type, "messageUnsupported");
        } else {
            panic!("expected Unsupported content details");
        }
    }

    #[test]
    fn tdlib_type_name_extracts_camel_case_name() {
        use tdlib_rs::enums::MessageContent;

        assert_eq!(
            tdlib_type_name(&MessageContent::MessageUnsupported),
            "messageUnsupported"
        );
        // A variant with data — the Debug format includes the inner struct
        let dice = MessageContent::MessageExpiredPhoto;
        assert_eq!(tdlib_type_name(&dice), "messageExpiredPhoto");
    }

    #[test]
    fn extract_basic_group_chat_create() {
        use tdlib_rs::enums::MessageContent;

        let content = MessageContent::MessageBasicGroupChatCreate(
            tdlib_rs::types::MessageBasicGroupChatCreate {
                title: "My Group".to_string(),
                member_user_ids: vec![100, 200, 300],
            },
        );
        let extracted = extract_message_data(&content);
        assert_eq!(extracted.content_type.as_deref(), Some("group_created"));
        assert_eq!(extracted.text, "Group created: My Group");
        assert!(!extracted.is_downloadable);
        if let Some(MessageContentDetails::BasicGroupChatCreate {
            title,
            member_user_ids,
        }) = &extracted.content
        {
            assert_eq!(title, "My Group");
            assert_eq!(member_user_ids, &vec![100, 200, 300]);
        } else {
            panic!("expected BasicGroupChatCreate content details");
        }
    }

    #[test]
    fn extract_chat_add_members() {
        use tdlib_rs::enums::MessageContent;

        let content =
            MessageContent::MessageChatAddMembers(tdlib_rs::types::MessageChatAddMembers {
                member_user_ids: vec![42, 99],
            });
        let extracted = extract_message_data(&content);
        assert_eq!(extracted.content_type.as_deref(), Some("members_added"));
        assert!(extracted.text.contains("42"));
        assert!(extracted.text.contains("99"));
        assert!(!extracted.is_downloadable);
        if let Some(MessageContentDetails::ChatAddMembers { member_user_ids }) = &extracted.content
        {
            assert_eq!(member_user_ids, &vec![42, 99]);
        } else {
            panic!("expected ChatAddMembers content details");
        }
    }

    #[test]
    fn extract_expired_photo() {
        use tdlib_rs::enums::MessageContent;

        let content = MessageContent::MessageExpiredPhoto;
        let extracted = extract_message_data(&content);
        assert_eq!(extracted.content_type.as_deref(), Some("expired_photo"));
        assert_eq!(extracted.text, "Expired photo");
        assert!(!extracted.is_downloadable);
    }

    #[test]
    fn extract_dice_message() {
        use tdlib_rs::enums::MessageContent;

        let content = MessageContent::MessageDice(tdlib_rs::types::MessageDice {
            initial_state: None,
            final_state: None,
            emoji: "🎲".to_string(),
            value: 5,
            success_animation_frame_number: 0,
        });
        let extracted = extract_message_data(&content);
        assert_eq!(extracted.content_type.as_deref(), Some("dice"));
        assert!(extracted.text.contains("🎲"));
        assert!(extracted.text.contains("5"));
        if let Some(MessageContentDetails::Dice { emoji, value }) = &extracted.content {
            assert_eq!(emoji, "🎲");
            assert_eq!(*value, 5);
        } else {
            panic!("expected Dice content details");
        }
    }

    #[test]
    fn format_timestamp_returns_iso_utc() {
        assert_eq!(format_timestamp(0), "1970-01-01T00:00:00Z");
        let ts = format_timestamp(1_700_000_000);
        assert!(ts.contains('T'));
        assert!(ts.ends_with('Z'));
    }

    #[test]
    fn edit_date_zero_maps_to_none() {
        let edit_date: i32 = 0;
        let result: Option<String> = if edit_date == 0 {
            None
        } else {
            Some(format_timestamp(edit_date))
        };
        assert_eq!(result, None);
    }

    #[test]
    fn edit_date_positive_maps_to_some_iso8601() {
        let edit_date: i32 = 1_700_000_000;
        let result: Option<String> = if edit_date == 0 {
            None
        } else {
            Some(format_timestamp(edit_date))
        };
        assert!(result.is_some());
        let date_str = result.unwrap();
        // Should be a valid ISO 8601 / RFC 3339 string
        assert!(date_str.contains('T'));
        assert!(date_str.ends_with('Z'));
        assert_eq!(date_str, "2023-11-14T22:13:20Z");
    }

    #[test]
    fn build_filename_marks_primary_for_multiple_files() {
        let primary = MessageFileRef {
            file_id: 1,
            is_primary: true,
            role: Some("main".to_string()),
            file_name: Some("clip.mp4".to_string()),
            mime_type: Some("video/mp4".to_string()),
            size_bytes: 1,
            expected_size_bytes: 1,
            local_path: None,
            remote_id: None,
            remote_unique_id: None,
            can_be_downloaded: true,
            is_downloaded: true,
        };
        let secondary = MessageFileRef {
            file_id: 2,
            is_primary: false,
            role: Some("alt".to_string()),
            file_name: Some("clip.mp4".to_string()),
            mime_type: Some("video/mp4".to_string()),
            size_bytes: 1,
            expected_size_bytes: 1,
            local_path: None,
            remote_id: None,
            remote_unique_id: None,
            can_be_downloaded: true,
            is_downloaded: true,
        };

        let p = build_download_filename(1, 2, &primary, Some("video"), true, 1);
        let s = build_download_filename(1, 2, &secondary, Some("video"), true, 2);
        assert!(p.contains("__primary"));
        assert!(s.contains("__file2"));
    }

    #[test]
    fn next_available_path_adds_numbered_suffix() {
        let tmp = tempdir().unwrap();
        let original = tmp.path().join("file.txt");
        std::fs::write(&original, "a").unwrap();

        let candidate = next_available_path(&original);
        assert_eq!(
            candidate.file_name().unwrap().to_string_lossy(),
            "file (1).txt"
        );
    }

    #[test]
    fn file_hash_comparison_detects_equal_and_different() {
        let tmp = tempdir().unwrap();
        let first = tmp.path().join("a.bin");
        let second = tmp.path().join("b.bin");
        let third = tmp.path().join("c.bin");

        std::fs::write(&first, b"same").unwrap();
        std::fs::write(&second, b"same").unwrap();
        std::fs::write(&third, b"different").unwrap();

        assert!(files_match_sha256(&first, &second).unwrap());
        assert!(!files_match_sha256(&first, &third).unwrap());
    }

    /// Main's chats in `chat_ids`, Archive's in `archive_ids`, each in its
    /// list's order, as TDLib holds them once both are loaded whole.
    struct TestChatSource {
        chat_ids: Vec<i64>,
        archive_ids: Vec<i64>,
        chats: HashMap<i64, ChatSnapshot>,
    }

    #[async_trait]
    impl ChatDataSource for TestChatSource {
        async fn fetch_chat_ids(&self, limit: i32) -> Result<Vec<i64>> {
            if limit <= 0 {
                return Ok(Vec::new());
            }
            let take = limit as usize;
            Ok(self.chat_ids.iter().cloned().take(take).collect())
        }

        async fn fetch_whole_list(&self, list: ChatListKind) -> Result<Vec<i64>> {
            Ok(match list {
                ChatListKind::Main => self.chat_ids.clone(),
                ChatListKind::Archive => self.archive_ids.clone(),
            })
        }

        async fn fetch_chat_snapshot(&self, chat_id: i64) -> Result<ChatSnapshot> {
            self.chats
                .get(&chat_id)
                .cloned()
                .ok_or_else(|| TgError::Other(format!("Missing chat {chat_id}")))
        }
    }

    fn chat_snapshot(
        id: i64,
        title: &str,
        unread_count: i32,
        chat_type: ChatTypeKind,
    ) -> ChatSnapshot {
        ChatSnapshot {
            id,
            title: title.to_string(),
            unread_count,
            last_message: None,
            chat_type,
            is_bot: None,
        }
    }

    #[tokio::test]
    async fn collect_filtered_chats_expands_limit_for_private_chats() {
        let chat_ids = vec![1, 2, 3, 4, 5, 6, 7];
        let mut chats = HashMap::new();
        chats.insert(1, chat_snapshot(1, "Group A", 0, ChatTypeKind::BasicGroup));
        chats.insert(2, chat_snapshot(2, "Group B", 1, ChatTypeKind::Supergroup));
        chats.insert(3, chat_snapshot(3, "Alice", 0, ChatTypeKind::Private));
        chats.insert(4, chat_snapshot(4, "Bob", 0, ChatTypeKind::Private));
        chats.insert(5, chat_snapshot(5, "Cara", 0, ChatTypeKind::Private));
        chats.insert(6, chat_snapshot(6, "Group C", 0, ChatTypeKind::BasicGroup));
        chats.insert(7, chat_snapshot(7, "Group D", 0, ChatTypeKind::Supergroup));

        let source = TestChatSource {
            chat_ids,
            archive_ids: Vec::new(),
            chats,
        };
        let result = collect_filtered_chats_from_source(&source, 3, is_private_chat)
            .await
            .unwrap();

        let ids: Vec<i64> = result.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec![3, 4, 5]);
    }

    fn channel_among_other_chats() -> TestChatSource {
        let mut chats = HashMap::new();
        chats.insert(1, chat_snapshot(1, "Town Feed", 3, ChatTypeKind::Channel));
        chats.insert(
            2,
            chat_snapshot(2, "Engineers", 0, ChatTypeKind::Supergroup),
        );
        chats.insert(3, chat_snapshot(3, "Family", 0, ChatTypeKind::BasicGroup));
        chats.insert(4, chat_snapshot(4, "Alice", 1, ChatTypeKind::Private));
        TestChatSource {
            chat_ids: vec![1, 2, 3, 4],
            archive_ids: Vec::new(),
            chats,
        }
    }

    fn channel_marks(chats: &[ChatInfo]) -> Vec<(i64, bool)> {
        chats.iter().map(|c| (c.id, c.is_channel)).collect()
    }

    #[tokio::test]
    async fn groups_lists_a_channel_and_marks_it() {
        let source = channel_among_other_chats();
        let result = collect_filtered_chats_from_source(&source, 50, is_group_chat)
            .await
            .unwrap();

        assert_eq!(
            channel_marks(&result),
            vec![(1, true), (2, false), (3, false)]
        );
    }

    #[tokio::test]
    async fn chats_still_leaves_a_channel_out() {
        let source = channel_among_other_chats();
        let result = collect_filtered_chats_from_source(&source, 50, is_private_chat)
            .await
            .unwrap();

        assert_eq!(channel_marks(&result), vec![(4, false)]);
    }

    #[tokio::test]
    async fn unread_marks_a_channel_too() {
        let source = channel_among_other_chats();
        let result = collect_filtered_chats_from_source(&source, 50, |chat| chat.unread_count > 0)
            .await
            .unwrap();

        assert_eq!(channel_marks(&result), vec![(1, true), (4, false)]);
    }

    #[tokio::test]
    async fn collect_filtered_chats_returns_partial_when_insufficient() {
        let chat_ids = vec![10, 11, 12, 13];
        let mut chats = HashMap::new();
        chats.insert(10, chat_snapshot(10, "Group", 0, ChatTypeKind::BasicGroup));
        chats.insert(11, chat_snapshot(11, "Unread A", 2, ChatTypeKind::Private));
        chats.insert(12, chat_snapshot(12, "Read", 0, ChatTypeKind::Private));
        chats.insert(
            13,
            chat_snapshot(13, "Unread B", 1, ChatTypeKind::Supergroup),
        );

        let source = TestChatSource {
            chat_ids,
            archive_ids: Vec::new(),
            chats,
        };
        let result = collect_filtered_chats_from_source(&source, 5, |chat| chat.unread_count > 0)
            .await
            .unwrap();

        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|c| c.unread_count > 0));
    }

    #[tokio::test]
    async fn collect_filtered_chats_handles_zero_limit() {
        let source = TestChatSource {
            chat_ids: vec![1, 2, 3],
            archive_ids: Vec::new(),
            chats: HashMap::new(),
        };

        let result = collect_filtered_chats_from_source(&source, 0, |_| true)
            .await
            .unwrap();
        assert!(result.is_empty());
    }

    /// 60 private chats and two groups in Main, three private chats and a
    /// group in Archive, and chat 7 in both lists (TDLib allows it in
    /// neither; the listing guards anyway).
    fn main_and_archive() -> TestChatSource {
        let mut chats = HashMap::new();
        let mut chat_ids = Vec::new();
        for id in 1..=60 {
            chats.insert(
                id,
                chat_snapshot(id, &format!("Friend {id}"), 0, ChatTypeKind::Private),
            );
            chat_ids.push(id);
        }
        chats.insert(
            -100,
            chat_snapshot(-100, "Climbing Club", 0, ChatTypeKind::Supergroup),
        );
        chats.insert(
            -101,
            chat_snapshot(-101, "Harbor News", 0, ChatTypeKind::Channel),
        );
        chat_ids.extend([-100, -101]);
        for id in 201..=203 {
            chats.insert(
                id,
                chat_snapshot(id, &format!("Old Friend {id}"), 0, ChatTypeKind::Private),
            );
        }
        chats.insert(
            -200,
            chat_snapshot(-200, "Class of 2009", 0, ChatTypeKind::BasicGroup),
        );
        TestChatSource {
            chat_ids,
            archive_ids: vec![201, 7, -200, 202, 203],
            chats,
        }
    }

    fn list_marks(chats: &[ChatInfo]) -> Vec<(i64, Option<bool>)> {
        chats.iter().map(|c| (c.id, c.archived)).collect()
    }

    #[tokio::test]
    async fn every_chat_lists_main_then_archive_each_once_with_no_cap() {
        let source = main_and_archive();
        let result = collect_chats_from_source(&source, ChatScope::All, is_private_chat)
            .await
            .unwrap();

        let mut expected: Vec<(i64, Option<bool>)> = (1..=60).map(|id| (id, Some(false))).collect();
        expected.extend([(201, Some(true)), (202, Some(true)), (203, Some(true))]);
        assert_eq!(list_marks(&result), expected);
        assert!(result.len() > 50);
    }

    #[tokio::test]
    async fn every_group_lists_main_then_archive_with_where_each_lives() {
        let source = main_and_archive();
        let result = collect_chats_from_source(&source, ChatScope::All, is_group_chat)
            .await
            .unwrap();

        assert_eq!(
            list_marks(&result),
            vec![(-100, Some(false)), (-101, Some(false)), (-200, Some(true))]
        );
    }

    #[tokio::test]
    async fn the_main_listing_answers_as_before() {
        let source = main_and_archive();
        let result =
            collect_chats_from_source(&source, ChatScope::Main { limit: 50 }, is_private_chat)
                .await
                .unwrap();

        assert_eq!(
            result.iter().map(|c| c.id).collect::<Vec<_>>(),
            (1..=50).collect::<Vec<_>>()
        );
        assert!(result.iter().all(|c| c.archived.is_none()));
        let row = serde_json::to_value(&result[0]).unwrap();
        assert!(row.get("archived").is_none(), "{row}");
    }

    #[tokio::test]
    async fn every_chat_names_a_chat_it_cannot_read() {
        let mut source = main_and_archive();
        source.chats.remove(&202);
        let err = collect_chats_from_source(&source, ChatScope::All, is_private_chat)
            .await
            .unwrap_err();

        assert!(
            err.to_string().contains("chat 202 of the Archive list"),
            "{err}"
        );
    }

    // --- collect_messages_paginated tests ---

    fn msg(id: i64) -> MessageInfo {
        MessageInfo {
            id,
            chat_id: 1,
            sender_id: Some(300),
            sender: "Alice".to_string(),
            sender_is_bot: Some(false),
            text: format!("msg {id}"),
            marks: vec![],
            date: "1h ago".to_string(),
            timestamp: 0,
            is_outgoing: false,
            edit_date: None,
            content_type: Some("text".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: None,
            reply_to_message_id: None,
            media_album_id: None,
            reactions: vec![],
        }
    }

    struct TestMessageSource {
        /// Each inner Vec is one batch returned per call (in order).
        batches: std::sync::Mutex<Vec<Vec<MessageInfo>>>,
    }

    impl TestMessageSource {
        fn new(batches: Vec<Vec<MessageInfo>>) -> Self {
            Self {
                batches: std::sync::Mutex::new(batches),
            }
        }
    }

    #[async_trait]
    impl MessageHistorySource for TestMessageSource {
        async fn fetch_batch(
            &self,
            _chat_id: i64,
            _from_message_id: i64,
            _offset: i32,
            _limit: i32,
        ) -> Result<Vec<MessageInfo>> {
            let mut batches = self.batches.lock().unwrap();
            if batches.is_empty() {
                Ok(vec![])
            } else {
                Ok(batches.remove(0))
            }
        }
    }

    #[tokio::test]
    async fn collect_messages_returns_exact_limit() {
        // Single batch has exactly `limit` messages.
        let source = TestMessageSource::new(vec![vec![msg(3), msg(2), msg(1)]]);
        let result = collect_messages_paginated(&source, 0, 3, None)
            .await
            .unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].id, 3);
        assert_eq!(result[2].id, 1);
    }

    #[tokio::test]
    async fn collect_messages_paginates_across_batches() {
        // TDLib returns 1 message per call; need 3 total.
        let source = TestMessageSource::new(vec![vec![msg(10)], vec![msg(9)], vec![msg(8)]]);
        let result = collect_messages_paginated(&source, 0, 3, None)
            .await
            .unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(
            result.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![10, 9, 8]
        );
    }

    #[tokio::test]
    async fn collect_messages_stops_at_limit_even_with_extra() {
        // Batch has more messages than limit; should stop at limit.
        let source = TestMessageSource::new(vec![vec![msg(5), msg(4), msg(3), msg(2), msg(1)]]);
        let result = collect_messages_paginated(&source, 0, 3, None)
            .await
            .unwrap();
        assert_eq!(result.len(), 3);
    }

    #[tokio::test]
    async fn collect_messages_retries_on_empty_then_succeeds() {
        // First two calls return empty (TDLib syncing), third returns data.
        let source = TestMessageSource::new(vec![vec![], vec![], vec![msg(1), msg(2), msg(3)]]);
        let result = collect_messages_paginated(&source, 0, 3, None)
            .await
            .unwrap();
        assert_eq!(result.len(), 3);
    }

    #[tokio::test]
    async fn collect_messages_returns_partial_when_exhausted() {
        // Only 2 messages exist but limit is 5; should return 2.
        let source = TestMessageSource::new(vec![vec![msg(2), msg(1)]]);
        let result = collect_messages_paginated(&source, 0, 5, None)
            .await
            .unwrap();
        assert_eq!(result.len(), 2);
    }

    #[tokio::test]
    async fn collect_messages_deduplicates_across_pages() {
        // Second batch repeats an ID from the first (can happen at page boundary).
        let source = TestMessageSource::new(vec![vec![msg(3), msg(2)], vec![msg(2), msg(1)]]);
        let result = collect_messages_paginated(&source, 0, 3, None)
            .await
            .unwrap();
        let ids: Vec<i64> = result.iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![3, 2, 1]);
    }

    #[tokio::test]
    async fn collect_messages_stops_at_boundary_id() {
        // Messages 10, 9, 8, 7, 6 — boundary at 7 means 10, 9, 8, 7 returned (inclusive).
        let source = TestMessageSource::new(vec![vec![msg(10), msg(9), msg(8), msg(7), msg(6)]]);
        let result = collect_messages_paginated(&source, 0, 10, Some(7))
            .await
            .unwrap();
        let ids: Vec<i64> = result.iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![10, 9, 8, 7]);
    }

    #[tokio::test]
    async fn collect_messages_boundary_and_limit_combined() {
        // Limit 2, boundary at 5. Messages: 10, 9, 8, 7, 6, 5.
        let source =
            TestMessageSource::new(vec![vec![msg(10), msg(9), msg(8), msg(7), msg(6), msg(5)]]);
        // Limit kicks in before boundary.
        let result = collect_messages_paginated(&source, 0, 2, Some(5))
            .await
            .unwrap();
        let ids: Vec<i64> = result.iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![10, 9]);
    }

    #[tokio::test]
    async fn collect_messages_boundary_across_batches() {
        // First batch: 10, 9. Second batch: 8, 7, 6. Boundary at 7 (inclusive).
        let source =
            TestMessageSource::new(vec![vec![msg(10), msg(9)], vec![msg(8), msg(7), msg(6)]]);
        let result = collect_messages_paginated(&source, 0, 10, Some(7))
            .await
            .unwrap();
        let ids: Vec<i64> = result.iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![10, 9, 8, 7]);
    }

    #[tokio::test]
    async fn collect_messages_boundary_above_all_returns_empty() {
        // All messages have id < boundary — none included.
        let source = TestMessageSource::new(vec![vec![msg(3), msg(2), msg(1)]]);
        let result = collect_messages_paginated(&source, 0, 10, Some(5))
            .await
            .unwrap();
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn collect_messages_boundary_is_inclusive_exact_match() {
        // Boundary at id=7 — message 7 must appear in results (inclusive semantics).
        // Simulates: messages at timestamps 10,9,8,7,6 and since_utc points to id=7.
        let source = TestMessageSource::new(vec![vec![
            msg(10),
            msg(9),
            msg(8),
            msg(7), // <-- boundary: should be INCLUDED
            msg(6),
            msg(5),
        ]]);
        let result = collect_messages_paginated(&source, 0, 20, Some(7))
            .await
            .unwrap();
        let ids: Vec<i64> = result.iter().map(|m| m.id).collect();
        assert!(ids.contains(&7), "boundary message (id=7) must be included");
        assert!(
            !ids.contains(&6),
            "message before boundary (id=6) must be excluded"
        );
        assert_eq!(ids, vec![10, 9, 8, 7]);
    }

    #[tokio::test]
    async fn collect_messages_boundary_excludes_the_probe_message() {
        // `boundary_from_probe` returns probe_id + 1, so the probed message (the
        // newest one *before* the cutoff) is itself excluded while everything
        // newer is kept.
        let source = TestMessageSource::new(vec![vec![msg(10), msg(9), msg(8), msg(7), msg(6)]]);
        let boundary = match boundary_from_probe(Some(8)) {
            BoundaryResult::BoundAt(id) => Some(id),
            other => panic!("expected BoundAt, got {other:?}"),
        };
        let result = collect_messages_paginated(&source, 0, 20, boundary)
            .await
            .unwrap();
        let ids: Vec<i64> = result.iter().map(|m| m.id).collect();
        assert_eq!(
            ids,
            vec![10, 9],
            "probe message (id=8) is before the cutoff and must be excluded"
        );
    }

    // --- collect_messages_forward tests ---
    //
    // `WindowedHistory` answers `fetch_batch` the way TDLib's `getChatHistory`
    // does (td/telegram/OrderedMessage.cpp, `OrderedMessages::get_history`),
    // rather than replaying scripted batches, so the walker is tested against
    // the window arithmetic it has to survive:
    //
    // - the anchor is the newest message with id <= `from_message_id`;
    // - an anchor that IS `from_message_id` uses up one of the `-offset` newer
    //   steps, so only `-offset - 1` strictly newer messages come back;
    // - `from_message_id` below every message anchors "before the first";
    // - walking off the newest message shrinks the answer rather than failing;
    // - TDLib may return fewer than asked (`cap`), dropping the far end of the
    //   window, and may answer empty while it loads (`empty_answers`).
    //
    // It also refuses any call outside TDLib's documented argument contract, so
    // a walker that asks for `offset <= -100` or `limit < -offset` fails here
    // rather than against the server.

    /// A TDLib message id for server message `n` (`n << 20`).
    fn mid(n: i64) -> i64 {
        n << 20
    }

    /// More calls than any walk in these tests needs by an order of magnitude.
    const RUNAWAY_WALK_CALLS: usize = 200;

    struct WindowedHistory {
        /// The chat's message ids, ascending.
        ids: Vec<i64>,
        /// Largest answer TDLib gives; the newest end of the window is dropped.
        cap: Option<usize>,
        /// How many calls answer empty before the history "arrives".
        empty_answers: std::sync::Mutex<usize>,
        /// Every call as `(from_message_id, offset, limit)`.
        calls: std::sync::Mutex<Vec<(i64, i32, i32)>>,
    }

    impl WindowedHistory {
        fn new(ids: Vec<i64>) -> Self {
            let mut ids = ids;
            ids.sort_unstable();
            Self {
                ids,
                cap: None,
                empty_answers: std::sync::Mutex::new(0),
                calls: std::sync::Mutex::new(vec![]),
            }
        }

        fn capped(mut self, cap: usize) -> Self {
            self.cap = Some(cap);
            self
        }

        fn empty_first(self, n: usize) -> Self {
            *self.empty_answers.lock().unwrap() = n;
            self
        }

        fn calls(&self) -> Vec<(i64, i32, i32)> {
            self.calls.lock().unwrap().clone()
        }

        /// The window TDLib returns, newest-first.
        fn window(&self, from_message_id: i64, offset: i32, limit: i32) -> Vec<i64> {
            let n = self.ids.len();
            if n == 0 {
                return vec![];
            }
            let mut steps = (-offset) as usize;
            let mut limit = limit as usize;
            // Index of the newest message with id <= from_message_id.
            let anchor = self.ids.iter().rposition(|&id| id <= from_message_id);
            let top = match anchor {
                Some(a) => {
                    if self.ids[a] == from_message_id {
                        if steps > 0 {
                            steps -= 1;
                        } else {
                            // offset 0 on an existing message starts strictly older.
                            if a == 0 {
                                return vec![];
                            }
                            return self.ids[..a].iter().rev().take(limit).copied().collect();
                        }
                    }
                    let top = (a + steps).min(n - 1);
                    limit -= steps - (top - a);
                    top
                }
                None => {
                    // Before the first message: walk forward from "nothing".
                    if steps == 0 {
                        return vec![];
                    }
                    let top = (steps - 1).min(n - 1);
                    limit -= steps - (top + 1);
                    top
                }
            };
            let mut out: Vec<i64> = self.ids[..=top].iter().rev().take(limit).copied().collect();
            if let Some(cap) = self.cap
                && out.len() > cap
            {
                out.drain(..out.len() - cap);
            }
            out
        }
    }

    #[async_trait]
    impl MessageHistorySource for WindowedHistory {
        async fn fetch_batch(
            &self,
            _chat_id: i64,
            from_message_id: i64,
            offset: i32,
            limit: i32,
        ) -> Result<Vec<MessageInfo>> {
            {
                let mut calls = self.calls.lock().unwrap();
                calls.push((from_message_id, offset, limit));
                // A walk that stops advancing would otherwise hang the test
                // binary instead of failing the test.
                if calls.len() > RUNAWAY_WALK_CALLS {
                    return Err(TgError::TdLib(format!(
                        "runaway walk: {} calls, last from {from_message_id}",
                        calls.len()
                    )));
                }
            }
            // TDLib's argument contract (td_api.tl, getChatHistory).
            if !(1..=100).contains(&limit) {
                return Err(TgError::TdLib(format!("limit {limit} out of 1..=100")));
            }
            if !(-99..=0).contains(&offset) {
                return Err(TgError::TdLib(format!("offset {offset} out of -99..=0")));
            }
            if limit < -offset {
                return Err(TgError::TdLib(format!("limit {limit} < -offset {offset}")));
            }
            // 0 means "from the last message": a forward walk must never anchor there.
            if from_message_id <= 0 {
                return Err(TgError::TdLib(format!(
                    "forward walk anchored at from_message_id {from_message_id}"
                )));
            }
            {
                let mut empty = self.empty_answers.lock().unwrap();
                if *empty > 0 {
                    *empty -= 1;
                    return Ok(vec![]);
                }
            }
            Ok(self
                .window(from_message_id, offset, limit)
                .into_iter()
                .map(msg)
                .collect())
        }
    }

    fn ids_of(messages: &[MessageInfo]) -> Vec<i64> {
        messages.iter().map(|m| m.id).collect()
    }

    fn mids(range: std::ops::RangeInclusive<i64>) -> Vec<i64> {
        range.map(mid).collect()
    }

    #[test]
    fn windowed_history_models_tdlib_offsets() {
        // Pin the fake itself, so the walker tests below test against TDLib's
        // arithmetic and not against a fake that agrees with the walker.
        let h = WindowedHistory::new(mids(1..=10));
        // Existing anchor: it uses up one step, so -3 yields 2 strictly newer.
        assert_eq!(
            h.window(mid(5), -3, 4),
            vec![mid(7), mid(6), mid(5), mid(4)]
        );
        // Missing anchor (message 5 deleted): -3 yields 3 strictly newer.
        let h = WindowedHistory::new(vec![mid(1), mid(2), mid(3), mid(4), mid(6), mid(7), mid(8)]);
        assert_eq!(
            h.window(mid(5), -3, 4),
            vec![mid(8), mid(7), mid(6), mid(4)]
        );
        // Offset 0 on an existing message is strictly older.
        let h = WindowedHistory::new(mids(1..=10));
        assert_eq!(h.window(mid(5), 0, 2), vec![mid(4), mid(3)]);
        // Walking off the newest message shrinks the answer.
        assert_eq!(h.window(mid(9), -5, 6), vec![mid(10), mid(9), mid(8)]);
        // Anchored before the first message.
        assert_eq!(h.window(1, -3, 4), vec![mid(3), mid(2), mid(1)]);
    }

    #[tokio::test]
    async fn forward_returns_the_oldest_limit_messages_when_the_gap_is_wider() {
        // 150 messages arrived after the HWM; the caller asks for 100. It must
        // get the OLDEST 100, so its MAX(id) cursor lands on 200 and the next
        // call picks up 201..=250. Newest-first would return 151..=250 and the
        // cursor would skip 101..=150 for good.
        let source = WindowedHistory::new(mids(1..=250));
        let result = collect_messages_forward(&source, 7, mid(100), 100)
            .await
            .unwrap();
        assert_eq!(ids_of(&result), mids(101..=200));
    }

    #[tokio::test]
    async fn forward_pages_the_whole_gap_across_calls() {
        // What the caller's catch-up loop does: advance the cursor to the last
        // id returned and ask again, until an answer comes back empty.
        let source = WindowedHistory::new(mids(1..=250));
        let mut cursor = mid(100);
        let mut seen = vec![];
        for _ in 0..10 {
            let page = collect_messages_forward(&source, 7, cursor, 60)
                .await
                .unwrap();
            if page.is_empty() {
                break;
            }
            cursor = page.last().unwrap().id;
            seen.extend(ids_of(&page));
        }
        assert_eq!(
            seen,
            mids(101..=250),
            "every message exactly once, in order"
        );
    }

    #[tokio::test]
    async fn forward_from_zero_starts_at_the_chats_oldest_message() {
        // A newly enabled chat (cursor 0) must start at the beginning, not at
        // the newest `limit` messages.
        let source = WindowedHistory::new(mids(5..=300));
        let result = collect_messages_forward(&source, 7, 0, 100).await.unwrap();
        assert_eq!(ids_of(&result), mids(5..=104));
        assert_eq!(
            source.calls()[0].0,
            mid(1),
            "anchor below every message: the smallest server message id"
        );
    }

    #[tokio::test]
    async fn forward_from_zero_includes_server_message_one() {
        // A channel's first message is server id 1 — the anchor itself.
        let source = WindowedHistory::new(mids(1..=10));
        let result = collect_messages_forward(&source, 7, 0, 3).await.unwrap();
        assert_eq!(ids_of(&result), mids(1..=3));
    }

    #[tokio::test]
    async fn forward_excludes_the_boundary_message() {
        let source = WindowedHistory::new(mids(1..=20));
        let result = collect_messages_forward(&source, 7, mid(10), 100)
            .await
            .unwrap();
        assert_eq!(ids_of(&result), mids(11..=20));
    }

    #[tokio::test]
    async fn forward_resumes_after_a_deleted_boundary_message() {
        // The HWM message was deleted since it was ingested: resume right after it.
        let ids: Vec<i64> = mids(1..=20)
            .into_iter()
            .filter(|&id| id != mid(10))
            .collect();
        let source = WindowedHistory::new(ids);
        let result = collect_messages_forward(&source, 7, mid(10), 100)
            .await
            .unwrap();
        assert_eq!(ids_of(&result), mids(11..=20));
    }

    #[tokio::test]
    async fn forward_survives_answers_smaller_than_requested() {
        // TDLib chooses how many messages to return. Short answers must neither
        // stop the walk early nor leave a hole.
        let source = WindowedHistory::new(mids(1..=250)).capped(7);
        let result = collect_messages_forward(&source, 7, mid(100), 100)
            .await
            .unwrap();
        assert_eq!(ids_of(&result), mids(101..=200));
    }

    #[tokio::test]
    async fn forward_with_nothing_newer_returns_empty_without_retrying() {
        // The common steady state: most chats have nothing new on a tick. TDLib
        // answers from the anchor with nothing after it — that is "caught up",
        // not "still loading", so it must cost one call and no retry sleeps.
        let source = WindowedHistory::new(mids(1..=20));
        let result = collect_messages_forward(&source, 7, mid(20), 100)
            .await
            .unwrap();
        assert!(result.is_empty());
        assert_eq!(source.calls().len(), 1);
    }

    #[tokio::test]
    async fn forward_stops_once_it_reaches_the_newest_message() {
        let source = WindowedHistory::new(mids(1..=20));
        let result = collect_messages_forward(&source, 7, mid(15), 100)
            .await
            .unwrap();
        assert_eq!(ids_of(&result), mids(16..=20));
        assert_eq!(
            source.calls().len(),
            2,
            "one call for the messages, one that proves there are no more"
        );
    }

    #[tokio::test]
    async fn forward_retries_while_tdlib_is_still_loading() {
        let source = WindowedHistory::new(mids(1..=20)).empty_first(2);
        let result = collect_messages_forward(&source, 7, mid(10), 100)
            .await
            .unwrap();
        assert_eq!(ids_of(&result), mids(11..=20));
    }

    #[tokio::test]
    async fn forward_gives_up_on_a_chat_that_stays_empty() {
        let source = WindowedHistory::new(vec![]);
        let result = collect_messages_forward(&source, 7, 0, 100).await.unwrap();
        assert!(result.is_empty());
        assert_eq!(source.calls().len(), MAX_EMPTY_HISTORY_ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn forward_limit_smaller_than_a_window_returns_exactly_limit() {
        let source = WindowedHistory::new(mids(1..=250));
        let result = collect_messages_forward(&source, 7, mid(100), 3)
            .await
            .unwrap();
        assert_eq!(ids_of(&result), mids(101..=103));
    }

    #[tokio::test]
    async fn forward_limit_zero_fetches_nothing() {
        let source = WindowedHistory::new(mids(1..=10));
        let result = collect_messages_forward(&source, 7, 0, 0).await.unwrap();
        assert!(result.is_empty());
        assert!(source.calls().is_empty());
    }

    #[test]
    fn boundary_probe_date_is_one_second_before_the_cutoff() {
        // TDLib answers "last message no later than date", so probing at cutoff-1
        // lands on the newest message strictly older than the cutoff. Probing at
        // the cutoff itself would return a message *at* the cutoff, which
        // `--since-utc` must include, not use as an exclusive bound.
        assert_eq!(boundary_probe_date(1772323200), 1772323199);
        assert_eq!(boundary_probe_date(1), 0);
        assert_eq!(boundary_probe_date(0), 0, "must not probe a negative date");
        // `--since-utc 1960-01-01` parses to a negative timestamp.
        assert_eq!(
            boundary_probe_date(-315619200),
            0,
            "pre-epoch cutoffs clamp instead of probing a negative date"
        );
    }

    #[test]
    fn boundary_from_probe_bounds_just_above_the_probe_message() {
        // The old mapping required the probed message's date to be >= the cutoff,
        // which TDLib's contract makes impossible — so it never produced a bound.
        assert_eq!(
            boundary_from_probe(Some(22311600128)),
            BoundaryResult::BoundAt(22311600129)
        );
    }

    #[test]
    fn boundary_from_probe_without_a_match_is_unbounded() {
        // TDLib 404s when no message predates the cutoff: the whole chat qualifies.
        assert_eq!(boundary_from_probe(None), BoundaryResult::None);
        assert_eq!(boundary_from_probe(Some(0)), BoundaryResult::None);
    }

    #[test]
    fn client_new_initializes_shutdown_flag_to_false() {
        let client = TdLibClient::new(12345, "test_hash".to_string()).unwrap();

        // Shutdown flag should be false initially
        assert!(!client.shutdown.load(Ordering::Relaxed));
    }

    #[test]
    fn client_new_initializes_receive_handle_to_none() {
        let client = TdLibClient::new(12345, "test_hash".to_string()).unwrap();

        // Can't easily check the mutex contents in sync test, but we can verify
        // the client was created successfully
        assert!(client.client_id.try_lock().is_ok());
    }

    #[test]
    fn client_new_initializes_client_id_to_none() {
        let client = TdLibClient::new(12345, "test_hash".to_string()).unwrap();

        // Client ID should be None before start() is called
        let client_id = client.client_id.try_lock().unwrap();
        assert!(client_id.is_none());
    }

    #[test]
    fn client_new_initializes_authenticated_to_false() {
        let client = TdLibClient::new(12345, "test_hash".to_string()).unwrap();

        let authenticated = client.authenticated.try_lock().unwrap();
        assert!(!*authenticated);
    }

    #[test]
    fn shutdown_flag_can_be_set() {
        let shutdown = Arc::new(AtomicBool::new(false));

        // Initially false
        assert!(!shutdown.load(Ordering::Relaxed));

        // Set to true
        shutdown.store(true, Ordering::Relaxed);
        assert!(shutdown.load(Ordering::Relaxed));
    }

    #[test]
    fn shutdown_flag_is_thread_safe() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_clone = shutdown.clone();

        // Spawn a thread that waits for shutdown
        let handle = std::thread::spawn(move || {
            while !shutdown_clone.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
            true
        });

        // Give the thread time to start
        std::thread::sleep(Duration::from_millis(50));

        // Signal shutdown
        shutdown.store(true, Ordering::Relaxed);

        // Thread should exit and return true
        let result = handle.join().unwrap();
        assert!(result);
    }

    #[test]
    fn receive_loop_exits_on_shutdown_signal() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_clone = shutdown.clone();
        let iterations = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let iterations_clone = iterations.clone();

        // Simulate a receive loop that checks shutdown flag
        let handle = std::thread::spawn(move || {
            loop {
                if shutdown_clone.load(Ordering::Relaxed) {
                    break;
                }
                iterations_clone.fetch_add(1, Ordering::Relaxed);
                // Simulate receive timeout (much shorter for testing)
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        // Let the loop run a few iterations
        std::thread::sleep(Duration::from_millis(50));

        // Signal shutdown
        shutdown.store(true, Ordering::Relaxed);

        // Wait for thread to exit
        handle.join().unwrap();

        // Verify the loop ran at least once before shutdown
        assert!(iterations.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn broadcast_channel_handles_no_receivers() {
        let (sender, _receiver) = tokio::sync::broadcast::channel::<i32>(100);

        // Dropping the receiver and sending should not panic
        drop(_receiver);

        // Send should return error (no receivers) but not panic
        let result = sender.send(42);
        assert!(result.is_err());
    }

    #[test]
    fn broadcast_channel_delivers_to_multiple_receivers() {
        let (sender, mut receiver1) = tokio::sync::broadcast::channel::<i32>(100);
        let mut receiver2 = sender.subscribe();

        // Send a value
        sender.send(42).unwrap();

        // Both receivers should get it
        assert_eq!(receiver1.try_recv().unwrap(), 42);
        assert_eq!(receiver2.try_recv().unwrap(), 42);
    }

    #[tokio::test]
    async fn client_shutdown_sets_flag() {
        let mut client = TdLibClient::new(12345, "test_hash".to_string()).unwrap();

        // Flag should be false initially
        assert!(!client.shutdown.load(Ordering::Relaxed));

        // Call shutdown (won't fully work without TDLib, but should set flag)
        client.shutdown().await;

        // Flag should now be true
        assert!(client.shutdown.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn send_confirmation_wait_receives_success_update() {
        use tokio::sync::broadcast;

        // Simulate the pattern used in send_message for waiting on updates
        let (sender, mut receiver) = broadcast::channel::<&str>(10);

        // Spawn a task that simulates TDLib sending the success update
        let sender_clone = sender.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = sender_clone.send("success");
        });

        // Wait for the update (simulating send_message logic)
        let timeout = Duration::from_secs(1);
        let result = tokio::time::timeout(timeout, receiver.recv()).await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().unwrap(), "success");
    }

    #[tokio::test]
    async fn send_confirmation_wait_handles_timeout() {
        use tokio::sync::broadcast;

        let (_sender, mut receiver) = broadcast::channel::<&str>(10);

        // Don't send anything - should timeout
        let timeout = Duration::from_millis(100);
        let result = tokio::time::timeout(timeout, receiver.recv()).await;

        // Should be a timeout error
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn send_confirmation_wait_receives_failure_update() {
        use tokio::sync::broadcast;

        let (sender, mut receiver) = broadcast::channel::<&str>(10);

        // Spawn a task that simulates TDLib sending the failure update
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = sender.send("failure");
        });

        let timeout = Duration::from_secs(1);
        let result = tokio::time::timeout(timeout, receiver.recv()).await;

        assert!(result.is_ok());
        assert_eq!(result.unwrap().unwrap(), "failure");
    }

    fn succeeded(old: i64, new: i64, chat: i64) -> SendOutcome {
        SendOutcome::Succeeded {
            old_message_id: old,
            message_id: new,
            chat_id: chat,
            reply_to: None,
        }
    }

    fn succeeded_replying(old: i64, new: i64, chat: i64, reply_to: Option<i64>) -> SendOutcome {
        SendOutcome::Succeeded {
            old_message_id: old,
            message_id: new,
            chat_id: chat,
            reply_to,
        }
    }

    fn names(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("f{i}.pdf")).collect()
    }

    fn failed(old: i64, error: &str) -> SendOutcome {
        SendOutcome::Failed {
            old_message_id: old,
            error: error.to_string(),
        }
    }

    /// The per-element record a media failure must carry. A failure without one
    /// is the defect itself: the caller reads `ok:false`, concludes nothing
    /// arrived, and resends what is already in the recipient's chat.
    fn partial_of(err: &TgError) -> PartialSendResult {
        match err.partial_send() {
            Some(partial) => partial.clone(),
            None => panic!("a media failure must carry its per-element record: {err}"),
        }
    }

    /// Every element of the request is accounted for exactly once, so "not in
    /// `delivered`" is a complete answer to "what still has to be sent".
    fn assert_covers(elements: &MediaElements, total: usize) {
        let mut indices: Vec<usize> = elements
            .delivered
            .iter()
            .map(|d| d.index)
            .chain(elements.failed.iter().map(|f| f.index))
            .chain(elements.unconfirmed.iter().copied())
            .collect();
        indices.sort_unstable();
        assert_eq!(indices, (0..total).collect::<Vec<_>>());
    }

    /// Drive the media wait loop over a channel of pre-classified outcomes.
    /// `classify` is `Some` here, so the test exercises the loop's bookkeeping
    /// without needing a `types::Message` it cannot construct.
    async fn await_outcomes(
        outcomes: Vec<SendOutcome>,
        capacity: usize,
        pending: &[i64],
        timeout_ms: u64,
    ) -> Result<SendResult> {
        let (sender, mut receiver) = broadcast::channel::<SendOutcome>(capacity);
        for outcome in outcomes {
            let _ = sender.send(outcome);
        }
        let names = names(pending.len());
        await_send_confirmations(
            &mut receiver,
            Some,
            pending,
            &names,
            7,
            Duration::from_millis(timeout_ms),
        )
        .await
    }

    #[tokio::test]
    async fn media_wait_reports_the_reply_the_server_accepted_on_the_first_element() {
        // The reply is read off the ACCEPTED first element — the caption carrier —
        // whatever the other elements say, and in whatever order they confirm.
        let res = await_outcomes(
            vec![
                succeeded_replying(-2, 901, 42, None),
                succeeded_replying(-1, 900, 42, Some(962_592_768)),
            ],
            16,
            &[-1, -2],
            500,
        )
        .await
        .unwrap();
        assert_eq!(res.reply_to_message_id, Some(962_592_768));

        // A first element the server accepted UNTHREADED reports no reply, even
        // though a later element kept one: the reader sees the first as the reply.
        let res = await_outcomes(
            vec![
                succeeded_replying(-1, 900, 42, None),
                succeeded_replying(-2, 901, 42, Some(962_592_768)),
            ],
            16,
            &[-1, -2],
            500,
        )
        .await
        .unwrap();
        assert_eq!(res.reply_to_message_id, None);

        // A re-announced confirmation does not overwrite the first one.
        let res = await_outcomes(
            vec![
                succeeded_replying(-1, 900, 42, None),
                succeeded_replying(-1, 900, 42, Some(962_592_768)),
            ],
            16,
            &[-1],
            500,
        )
        .await
        .unwrap();
        assert_eq!(res.reply_to_message_id, None);
    }

    #[tokio::test]
    async fn media_wait_returns_the_first_elements_real_id() {
        // An album's caption is on its first element, so that is the id a
        // caller records — and it must be the confirmed one, not the temporary.
        // Confirmations arrive in reverse, because TDLib uploads in parallel
        // and the record is indexed by the caller's `files` order, not arrival.
        let res = await_outcomes(
            vec![succeeded(-2, 901, 42), succeeded(-1, 900, 42)],
            16,
            &[-1, -2],
            500,
        )
        .await
        .unwrap();
        assert_eq!(res.message_id, 900);
        assert_eq!(res.chat_id, 42);

        let elements = res.elements.expect("a media send reports its elements");
        assert_eq!(
            elements.delivered,
            vec![
                DeliveredElement {
                    index: 0,
                    message_id: 900
                },
                DeliveredElement {
                    index: 1,
                    message_id: 901
                },
            ]
        );
        assert!(elements.failed.is_empty());
        assert!(elements.unconfirmed.is_empty());
        assert_covers(&elements, 2);
    }

    #[tokio::test]
    async fn media_wait_requires_every_element_to_be_confirmed() {
        // One of two confirmed is not a sent album. The deadline expiring with
        // an element outstanding is an ERROR — never an Ok with a temporary id,
        // which is the whole difference from the text path.
        //
        // But the element that WAS confirmed is in the recipient's chat, and
        // the failure has to say so: a caller that reads this as "nothing
        // arrived" resends both files and the recipient keeps the first twice.
        let err = await_outcomes(vec![succeeded(-1, 900, 42)], 16, &[-1, -2], 150)
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("1 of 2 file(s) were still uploading"),
            "{text}"
        );
        assert!(text.contains("check the chat before resending"), "{text}");
        assert!(text.contains("ALREADY DELIVERED"), "{text}");

        let partial = partial_of(&err);
        assert_eq!(partial.chat_id, 42);
        assert_eq!(
            partial.elements.delivered,
            vec![DeliveredElement {
                index: 0,
                message_id: 900
            }]
        );
        // The outstanding element is UNCONFIRMED, not failed: TDLib is still
        // uploading it, so resending it is a possible duplicate and only a
        // human looking at the chat can tell.
        assert_eq!(partial.elements.unconfirmed, vec![1]);
        assert!(partial.elements.failed.is_empty());
        assert_covers(&partial.elements, 2);
        // The property this exists for, stated as a caller would test it.
        assert!(!partial.elements.delivered.is_empty());
    }

    #[tokio::test]
    async fn media_wait_reports_which_element_failed() {
        let err = await_outcomes(
            vec![
                succeeded(-1, 900, 42),
                failed(-2, "PHOTO_INVALID_DIMENSIONS"),
            ],
            16,
            &[-1, -2],
            500,
        )
        .await
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("files[1]"), "{text}");
        assert!(text.contains("f1.pdf"), "{text}");
        assert!(text.contains("PHOTO_INVALID_DIMENSIONS"), "{text}");
        // Naming the failure is not enough; the prose must lead with what the
        // recipient already has.
        assert!(text.contains("ALREADY DELIVERED"), "{text}");
        assert!(text.contains("as message 900"), "{text}");

        let partial = partial_of(&err);
        assert_eq!(
            partial.elements.delivered,
            vec![DeliveredElement {
                index: 0,
                message_id: 900
            }]
        );
        assert_eq!(
            partial.elements.failed,
            vec![FailedElement {
                index: 1,
                error: "PHOTO_INVALID_DIMENSIONS".to_string()
            }]
        );
        assert!(partial.elements.unconfirmed.is_empty());
        assert_covers(&partial.elements, 2);
    }

    #[tokio::test]
    async fn media_wait_keeps_waiting_after_the_first_failure() {
        // The defect, as a test. Element 1 fails BEFORE element 0 is confirmed;
        // returning at the failure abandons element 0 while TDLib is still
        // uploading it, so the caller is told the send failed, retries the whole
        // album, and the recipient gets element 0 twice. The wait must run until
        // every element is resolved.
        let err = await_outcomes(
            vec![
                failed(-2, "PHOTO_INVALID_DIMENSIONS"),
                succeeded(-1, 900, 42),
            ],
            16,
            &[-1, -2],
            500,
        )
        .await
        .unwrap_err();

        let partial = partial_of(&err);
        assert_eq!(
            partial.elements.delivered,
            vec![DeliveredElement {
                index: 0,
                message_id: 900
            }],
            "the element confirmed AFTER the failure must still be reported"
        );
        assert_eq!(partial.elements.failed.len(), 1);
        assert!(partial.elements.unconfirmed.is_empty());
        assert_covers(&partial.elements, 2);
    }

    #[tokio::test]
    async fn media_wait_reports_every_class_at_once() {
        // Three elements, three outcomes: delivered, failed, and left
        // uploading when the deadline expires. Each calls for a different
        // action, so each has to be named separately — "2 of 3 failed" would
        // hide that one of the two is safe to resend and the other is not.
        let err = await_outcomes(
            vec![succeeded(-1, 900, 42), failed(-2, "FILE_PARTS_INVALID")],
            16,
            &[-1, -2, -3],
            150,
        )
        .await
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("ALREADY DELIVERED"), "{text}");
        assert!(text.contains("safe to resend"), "{text}");
        assert!(text.contains("still unconfirmed"), "{text}");

        let partial = partial_of(&err);
        assert_eq!(partial.elements.delivered.len(), 1);
        assert_eq!(partial.elements.failed.len(), 1);
        assert_eq!(partial.elements.unconfirmed, vec![2]);
        assert_covers(&partial.elements, 3);
    }

    #[tokio::test]
    async fn media_wait_reports_the_chat_even_when_the_first_element_failed() {
        // `chat_id` comes from a confirmation, and the first element is the one
        // that normally supplies it. When that element is the one that failed,
        // the record must still name the chat Telegram confirmed the others in.
        let err = await_outcomes(
            vec![
                failed(-1, "PHOTO_INVALID_DIMENSIONS"),
                succeeded(-2, 901, 42),
            ],
            16,
            &[-1, -2],
            500,
        )
        .await
        .unwrap_err();
        let partial = partial_of(&err);
        assert_eq!(partial.chat_id, 42);
        assert_eq!(
            partial.elements.delivered,
            vec![DeliveredElement {
                index: 1,
                message_id: 901
            }]
        );
    }

    #[tokio::test]
    async fn media_wait_ignores_confirmations_for_other_messages() {
        // Another caller's send must not confirm ours — and must not make the
        // loop return early either.
        let err = await_outcomes(vec![succeeded(-99, 1, 1)], 16, &[-1], 150)
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("1 of 1 file(s) were still uploading"),
            "{text}"
        );
        // Here "nothing was delivered" is TRUE, and the record says it the only
        // way that is actionable: an empty `delivered` beside the index that is
        // still in flight.
        let partial = partial_of(&err);
        assert!(partial.elements.delivered.is_empty());
        assert_eq!(partial.elements.unconfirmed, vec![0]);
        assert!(!text.contains("ALREADY DELIVERED"), "{text}");
    }

    #[tokio::test]
    async fn media_wait_counts_a_repeated_failure_once() {
        // The `Delivered` half of this is `media_wait_tolerates_a_repeated_
        // confirmation`; a re-announced FAILURE must not decrement the
        // outstanding count twice either, which would end the wait with the
        // other element still in flight and report it as failed.
        let err = await_outcomes(
            vec![
                failed(-1, "PHOTO_INVALID_DIMENSIONS"),
                failed(-1, "PHOTO_INVALID_DIMENSIONS"),
            ],
            16,
            &[-1, -2],
            150,
        )
        .await
        .unwrap_err();
        let partial = partial_of(&err);
        assert_eq!(partial.elements.failed.len(), 1);
        assert_eq!(partial.elements.unconfirmed, vec![1]);
        assert_covers(&partial.elements, 2);
    }

    #[tokio::test]
    async fn media_wait_survives_a_lagged_receiver() {
        // The bug this exists to prevent: the text path treats a `Lagged` as a
        // closed channel, which would fail a send whose confirmation is still
        // in the buffer. Four outcomes into a 2-slot channel forces the first
        // `recv` to report a lag; the confirmation is among the survivors.
        let res = await_outcomes(
            vec![
                succeeded(-90, 1, 1),
                succeeded(-91, 2, 1),
                succeeded(-92, 3, 1),
                succeeded(-1, 900, 42),
            ],
            2,
            &[-1],
            500,
        )
        .await
        .unwrap();
        assert_eq!(res.message_id, 900);
    }

    #[tokio::test]
    async fn media_wait_reports_a_closed_channel_rather_than_succeeding() {
        let (sender, mut receiver) = broadcast::channel::<SendOutcome>(4);
        drop(sender);
        let names = names(1);
        let err = await_send_confirmations(
            &mut receiver,
            Some,
            &[-1],
            &names,
            7,
            Duration::from_millis(500),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("update channel closed"), "{err}");
        assert!(err.contains("0 of 1 file(s) were confirmed"), "{err}");
    }

    #[tokio::test]
    async fn media_wait_reports_a_delivered_element_when_the_channel_closes() {
        // A closed channel is as much a partial outcome as a deadline: the
        // element already confirmed stays confirmed.
        let (sender, mut receiver) = broadcast::channel::<SendOutcome>(4);
        let _ = sender.send(succeeded(-1, 900, 42));
        drop(sender);
        let names = names(2);
        let err = await_send_confirmations(
            &mut receiver,
            Some,
            &[-1, -2],
            &names,
            7,
            Duration::from_millis(500),
        )
        .await
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("1 of 2 file(s) were confirmed"), "{text}");
        assert!(text.contains("ALREADY DELIVERED"), "{text}");
        let partial = partial_of(&err);
        assert_eq!(
            partial.elements.delivered,
            vec![DeliveredElement {
                index: 0,
                message_id: 900
            }]
        );
        assert_eq!(partial.elements.unconfirmed, vec![1]);
    }

    #[tokio::test]
    async fn media_wait_tolerates_a_repeated_confirmation() {
        // TDLib is free to re-announce; counting the same element twice would
        // underflow the outstanding count.
        let res = await_outcomes(
            vec![
                succeeded(-1, 900, 42),
                succeeded(-1, 900, 42),
                succeeded(-2, 901, 42),
            ],
            16,
            &[-1, -2],
            500,
        )
        .await
        .unwrap();
        assert_eq!(res.message_id, 900);
        let elements = res.elements.expect("a media send reports its elements");
        assert_eq!(
            elements.delivered.len(),
            2,
            "one record per element, not one per update"
        );
        assert_covers(&elements, 2);
    }

    #[test]
    fn a_single_file_is_not_an_album() {
        // TDLib's albums carry 2-10 contents and it REFUSES a one-element
        // album, so one file — including the one file left over from a caller
        // resending the rest of a partial send — goes out as a plain
        // `sendMessage`.
        assert!(!is_album(1));
        assert!(is_album(2));
        assert!(is_album(crate::media::MAX_FILES));
    }

    #[test]
    fn a_partly_accepted_album_reports_the_queued_elements_as_unconfirmed() {
        // TDLib accepted 0 and 1 and refused 2. The two it took are uploading:
        // calling them failed would invite a resend of files that may yet
        // arrive, and calling the refused one unconfirmed would leave a caller
        // afraid to resend the one element it safely can.
        let states = partly_queued_states(2, 4, "TDLib did not accept this element into the album");
        let elements = summarise(&states);
        assert_eq!(elements.unconfirmed, vec![0, 1]);
        assert_eq!(
            elements.failed.iter().map(|f| f.index).collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert!(elements.delivered.is_empty());
        assert_covers(&elements, 4);
    }

    #[tokio::test]
    async fn shutdown_completes_within_timeout() {
        let mut client = TdLibClient::new(12345, "test_hash".to_string()).unwrap();

        // Shutdown should complete within a reasonable time even without TDLib running
        let start = tokio::time::Instant::now();
        client.shutdown().await;
        let elapsed = start.elapsed();

        // Should complete within 3 seconds for a fresh client with no receive thread.
        assert!(elapsed < Duration::from_secs(3));
        assert!(client.shutdown.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn shutdown_joins_receive_thread_handle() {
        let mut client = TdLibClient::new(12345, "test_hash".to_string()).unwrap();

        let shutdown_flag = client.shutdown.clone();
        let exited = Arc::new(AtomicBool::new(false));
        let exited_clone = exited.clone();

        let handle = std::thread::spawn(move || {
            while !shutdown_flag.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
            exited_clone.store(true, Ordering::Relaxed);
        });

        *client.receive_handle.lock().await = Some(handle);
        client.shutdown().await;

        assert!(exited.load(Ordering::Relaxed));
        assert!(client.receive_handle.lock().await.is_none());
    }

    // --- wait_for_connection_sync tests ---

    #[tokio::test]
    async fn wait_for_sync_returns_immediately_when_already_ready() {
        let (tx, rx) = broadcast::channel::<tdlib_rs::enums::Update>(16);
        let start = tokio::time::Instant::now();
        let ready = tdlib_rs::enums::ConnectionState::Ready;
        let synced = wait_for_connection_sync(rx, ready, Duration::from_secs(5)).await;
        assert_eq!(synced, Synced::Done);
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(100),
            "should return immediately, took {elapsed:?}"
        );
        drop(tx);
    }

    #[tokio::test]
    async fn wait_for_sync_waits_for_connection_ready() {
        use tdlib_rs::enums::{ConnectionState, Update};
        let (tx, rx) = broadcast::channel::<Update>(16);

        // Send ConnectionState::Ready after a short delay
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tx.send(Update::ConnectionState(
                tdlib_rs::types::UpdateConnectionState {
                    state: ConnectionState::Ready,
                },
            ));
        });

        let start = tokio::time::Instant::now();
        let connecting = ConnectionState::Connecting;
        let synced = wait_for_connection_sync(rx, connecting, Duration::from_secs(5)).await;
        assert_eq!(synced, Synced::Done);
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "should resolve quickly after Ready, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn wait_for_sync_times_out_when_no_ready() {
        let (tx, rx) = broadcast::channel::<tdlib_rs::enums::Update>(16);

        // Send non-Ready updates to keep the receiver alive
        tokio::spawn(async move {
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = tx.send(tdlib_rs::enums::Update::ConnectionState(
                    tdlib_rs::types::UpdateConnectionState {
                        state: tdlib_rs::enums::ConnectionState::Updating,
                    },
                ));
            }
        });

        let timeout = Duration::from_millis(200);
        let start = tokio::time::Instant::now();
        let connecting = tdlib_rs::enums::ConnectionState::Connecting;
        let synced = wait_for_connection_sync(rx, connecting, timeout).await;
        assert_eq!(synced, Synced::TimedOut { online: true });
        let elapsed = start.elapsed();
        assert!(
            elapsed >= timeout,
            "should wait at least the timeout duration, took {elapsed:?}"
        );
        assert!(
            elapsed < timeout + Duration::from_millis(200),
            "should not wait much longer than timeout, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn a_sync_without_a_network_times_out_offline() {
        use tdlib_rs::enums::{ConnectionState, Update};
        // Never reached Telegram, and reached it and lost it again.
        for seen in [
            vec![],
            vec![ConnectionState::Updating, ConnectionState::Connecting],
        ] {
            let (tx, rx) = broadcast::channel::<Update>(16);
            for state in seen {
                tx.send(Update::ConnectionState(
                    tdlib_rs::types::UpdateConnectionState { state },
                ))
                .unwrap();
            }
            let waited = Duration::from_millis(50);
            assert_eq!(
                wait_for_connection_sync(rx, ConnectionState::WaitingForNetwork, waited).await,
                Synced::TimedOut { online: false }
            );
        }
    }

    /// Replicates the auth-wait recv loop pattern from start() to test
    /// that Lagged errors are handled without aborting.
    async fn auth_wait_loop(
        mut receiver: broadcast::Receiver<tdlib_rs::enums::Update>,
    ) -> std::result::Result<(), String> {
        use tdlib_rs::enums::{AuthorizationState, Update};

        loop {
            match receiver.recv().await {
                Ok(update) => {
                    if let Update::AuthorizationState(state) = update
                        && state.authorization_state == AuthorizationState::Ready
                    {
                        return Ok(());
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    continue;
                }
                Err(e) => {
                    return Err(format!("Update channel error: {}", e));
                }
            }
        }
    }

    #[tokio::test]
    async fn start_auth_loop_recovers_from_channel_lag() {
        use tdlib_rs::enums::{AuthorizationState, Update};

        // Small capacity to easily trigger Lagged
        let (tx, rx) = broadcast::channel::<Update>(4);

        tokio::spawn(async move {
            // Overflow the channel — receiver will get Lagged on next recv
            for _ in 0..8 {
                let _ = tx.send(Update::ConnectionState(
                    tdlib_rs::types::UpdateConnectionState {
                        state: tdlib_rs::enums::ConnectionState::Updating,
                    },
                ));
            }
            // After lag, send the AuthorizationState::Ready the loop waits for
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tx.send(Update::AuthorizationState(
                tdlib_rs::types::UpdateAuthorizationState {
                    authorization_state: AuthorizationState::Ready,
                },
            ));
        });

        let result = tokio::time::timeout(Duration::from_secs(2), auth_wait_loop(rx)).await;
        assert!(result.is_ok(), "should not timeout");
        assert!(
            result.unwrap().is_ok(),
            "should not return Update channel error"
        );
    }

    #[tokio::test]
    async fn start_auth_loop_fails_on_lag_without_handling() {
        use tdlib_rs::enums::{AuthorizationState, Update};

        // Replicate the OLD (broken) pattern: Lagged falls through to Err(e)
        async fn auth_wait_loop_no_lag_handling(
            mut receiver: broadcast::Receiver<Update>,
        ) -> std::result::Result<(), String> {
            loop {
                match receiver.recv().await {
                    Ok(update) => {
                        if let Update::AuthorizationState(state) = update
                            && matches!(state.authorization_state, AuthorizationState::Ready)
                        {
                            return Ok(());
                        }
                    }
                    // No Lagged handler — this is the bug
                    Err(e) => {
                        return Err(format!("Update channel error: {}", e));
                    }
                }
            }
        }

        let (tx, rx) = broadcast::channel::<Update>(4);

        tokio::spawn(async move {
            for _ in 0..8 {
                let _ = tx.send(Update::ConnectionState(
                    tdlib_rs::types::UpdateConnectionState {
                        state: tdlib_rs::enums::ConnectionState::Updating,
                    },
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = tx.send(Update::AuthorizationState(
                tdlib_rs::types::UpdateAuthorizationState {
                    authorization_state: AuthorizationState::Ready,
                },
            ));
        });

        let result =
            tokio::time::timeout(Duration::from_secs(2), auth_wait_loop_no_lag_handling(rx)).await;
        assert!(result.is_ok(), "should not timeout");
        let inner = result.unwrap();
        assert!(
            inner.is_err(),
            "without Lagged handling, should return error"
        );
        assert!(
            inner.unwrap_err().contains("channel lagged"),
            "error should mention channel lag"
        );
    }
}

/// Tests that exercise the real TDLib markup parser rather than a mock.
///
/// `parseTextEntities` is a TDLib **static** request: it answers on a client
/// that has never called `setTdlibParameters`, so these tests need no
/// credentials, open no database, touch no files and make no network call.
/// tdlib-rs 1.4.0 exposes no synchronous `td_execute` binding, so the response
/// still comes back through the global receive queue and a receive loop has to
/// be running — hence the harness below.
///
/// Everything here covers what a mock cannot: `MockClient` records
/// `(chat_id, text, parse_mode)` and never parses, so without these tests a
/// refactor could keep the parse call for validation, put the *raw* markup back
/// into `InputMessageText`, and stay green while every formatted message went
/// out with literal `<b>` tags.
#[cfg(test)]
mod tdlib_parse_tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use tdlib_rs::enums::{AuthorizationState, Update};

    /// How long teardown will wait for TDLib to confirm the client is closed.
    /// Generous: it is a backstop against a hang, not a tuning knob.
    const CLOSE_TIMEOUT: Duration = Duration::from_secs(30);

    /// The one receive loop the whole test binary is allowed to have.
    ///
    /// Two constraints shape this, and both abort the process rather than
    /// failing a test, so neither is optional:
    ///
    /// * **Two threads inside `td_receive` at once.** TDLib detects it and
    ///   aborts ("Receive must not be called simultaneously from two different
    ///   threads"), so a harness that starts a loop per test SIGABRTs as soon
    ///   as `cargo test` runs two of them in parallel. Users are counted
    ///   instead, and the lock below is held across teardown so a replacement
    ///   loop cannot start while this one is still parked in `td_receive`.
    ///
    /// * **A client that is never closed.** TDLib frees a client's resources
    ///   only after it has reported `authorizationStateClosed` — "All resources
    ///   will be freed only after authorizationStateClosed has been received" —
    ///   and a process that exits with one still open aborts inside TDLib's own
    ///   teardown, *after* every test has already reported ok. That is not
    ///   theoretical: it turned `main` red on a commit whose PR run was green,
    ///   with `test result: ok. 319 passed` immediately followed by SIGABRT and
    ///   no image published. Measured by running this very binary in a loop on
    ///   4 cores against libtdjson 1.8.61: 15 of 100 runs aborted without the
    ///   close, 0 of 100 with it. So the last user out closes the client, and
    ///   the loop runs until TDLib confirms `Closed` rather than until a
    ///   shutdown flag is set.
    static RECEIVE_LOOP: Mutex<Option<ReceiveLoop>> = Mutex::new(None);

    struct ReceiveLoop {
        users: usize,
        client_id: i32,
        /// `true` once TDLib confirmed the client reached `Closed`.
        handle: Option<std::thread::JoinHandle<bool>>,
    }

    /// Pump TDLib's global receive queue until `client_id` reports
    /// `authorizationStateClosed`, and report whether it did.
    ///
    /// The deadline is a backstop so a lost update can never hang CI; missing
    /// the confirmation is surfaced by the caller rather than ignored, because
    /// it means the process is once again exiting with a live client.
    fn receive_until_closed(client_id: i32) -> bool {
        let deadline = Instant::now() + CLOSE_TIMEOUT;
        while Instant::now() < deadline {
            if let Some((Update::AuthorizationState(update), id)) = tdlib_rs::receive()
                && id == client_id
                && matches!(update.authorization_state, AuthorizationState::Closed)
            {
                return true;
            }
        }
        false
    }

    /// Keeps the shared receive loop alive for as long as it is held.
    struct TdlibGuard;

    impl TdlibGuard {
        fn acquire() -> (Self, i32) {
            let mut slot = RECEIVE_LOOP.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = slot.as_mut() {
                existing.users += 1;
                return (Self, existing.client_id);
            }

            // Silence TDLib's default (very chatty) logging before the client
            // exists, so none of it reaches the test output. The async
            // `setLogVerbosityLevel` cannot: it only takes effect once TDLib is
            // already up and has logged its startup banner.
            set_tdlib_log_verbosity(0);
            let client_id = tdlib_rs::create_client();
            let handle = std::thread::spawn(move || receive_until_closed(client_id));
            *slot = Some(ReceiveLoop {
                users: 1,
                client_id,
                handle: Some(handle),
            });
            (Self, client_id)
        }
    }

    impl Drop for TdlibGuard {
        fn drop(&mut self) {
            // The lock is deliberately held across the close and the join:
            // releasing it first would let the next test start a second loop
            // while this one is still parked in `td_receive`.
            let mut slot = RECEIVE_LOOP.lock().unwrap_or_else(|e| e.into_inner());
            let running = slot.as_mut().expect("loop must outlive its users");
            running.users -= 1;
            if running.users > 0 {
                return;
            }
            let client_id = running.client_id;
            let handle = running.handle.take().expect("loop is joined exactly once");
            *slot = None;

            // `close` is async, `drop` is not, and we are already inside the
            // `#[tokio::test]` runtime, so `block_on` here would panic — hence a
            // short-lived thread with its own runtime. The receive loop is still
            // up, which is what delivers this request's response and, after it,
            // the `Closed` update the loop is waiting for. The timeout only
            // guards against that response never arriving; it is not a poll.
            let closed_ack = std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("closer runtime must build")
                    .block_on(async {
                        tokio::time::timeout(CLOSE_TIMEOUT, tdlib_rs::functions::close(client_id))
                            .await
                    })
            })
            .join()
            .expect("closer thread must not panic");

            let saw_closed = handle.join().expect("receive loop must not panic");

            // Both failures mean the process is about to exit with a live TDLib
            // client, i.e. back to the intermittent abort. Fail loudly here,
            // where the cause is still legible, rather than at exit where it is
            // an unattributed SIGABRT after every test has passed.
            closed_ack
                .unwrap_or_else(|_| panic!("TDLib did not answer close within {CLOSE_TIMEOUT:?}"))
                .expect("TDLib rejected close");
            assert!(
                saw_closed,
                "TDLib client {client_id} never reported authorizationStateClosed within \
                 {CLOSE_TIMEOUT:?}"
            );
        }
    }

    /// Run `f` against a live TDLib client id with the shared receive loop up.
    async fn with_tdlib<F, Fut, R>(f: F) -> R
    where
        F: FnOnce(i32) -> Fut,
        Fut: std::future::Future<Output = R>,
    {
        let (_guard, client_id) = TdlibGuard::acquire();
        f(client_id).await
    }

    /// The `FormattedText` actually handed to TDLib, i.e. what the recipient gets.
    fn sent_text(
        content: &tdlib_rs::enums::InputMessageContent,
    ) -> &tdlib_rs::types::FormattedText {
        match content {
            tdlib_rs::enums::InputMessageContent::InputMessageText(t) => &t.text,
            other => panic!("expected InputMessageText, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn html_body_reaches_input_message_text_parsed_not_raw() {
        // The one property no mock can prove: the *parsed* FormattedText —
        // entities and all — is what lands in `InputMessageText`, not the raw
        // markup. A refactor that keeps the parse call only for validation and
        // rebuilds `FormattedText { text, entities: vec![] }` for the send is
        // exactly the "literal <b> tags reach the recipient" regression this
        // branch exists to prevent, and this test is what catches it.
        with_tdlib(|cid| async move {
            let content = build_text_content("<b>🚀 ok</b>", Some(ParseMode::Html), cid)
                .await
                .expect("valid HTML must parse");
            let text = sent_text(&content);

            assert_eq!(text.text, "🚀 ok", "markup must be stripped from the body");
            assert_eq!(
                text.entities.len(),
                1,
                "the bold run must survive as an entity"
            );
            let entity = &text.entities[0];
            assert_eq!(entity.r#type, tdlib_rs::enums::TextEntityType::Bold);
            // UTF-16 units, computed by TDLib: 🚀 is 2 units, so "🚀 ok" is 5.
            assert_eq!(entity.offset, 0);
            assert_eq!(entity.length, 5);

            match content {
                tdlib_rs::enums::InputMessageContent::InputMessageText(t) => {
                    assert!(t.clear_draft, "clear_draft must stay set");
                    assert!(t.link_preview_options.is_none());
                }
                other => panic!("expected InputMessageText, got {other:?}"),
            }
        })
        .await;
    }

    #[tokio::test]
    async fn absent_parse_mode_carries_the_body_verbatim() {
        // The contract's "absent means today's behaviour, byte-for-byte": no
        // parse, no entities, and markup-looking characters left untouched.
        with_tdlib(|cid| async move {
            let raw = "**not markdown** <b>not html</b> _x_";
            let content = build_text_content(raw, None, cid)
                .await
                .expect("plain text is never refused");
            let text = sent_text(&content);
            assert_eq!(text.text, raw);
            assert!(text.entities.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn markdown_v2_parses_under_version_2_rules() {
        // `tdlib_parse_mode_markdown_is_version_2` pins the enum; this pins the
        // behaviour end to end. `__x__` is Underline under parser version 2 and
        // is not an entity at all under the legacy version 0/1 parser, so a
        // silent downgrade to the laxer mode fails here.
        with_tdlib(|cid| async move {
            let content = build_text_content("__x__", Some(ParseMode::MarkdownV2), cid)
                .await
                .expect("valid MarkdownV2 must parse");
            let text = sent_text(&content);
            assert_eq!(text.text, "x");
            assert_eq!(text.entities.len(), 1, "version 1 would yield no entity");
            assert_eq!(
                text.entities[0].r#type,
                tdlib_rs::enums::TextEntityType::Underline
            );
        })
        .await;
    }

    #[tokio::test]
    async fn entity_offsets_are_utf16_and_tg_never_touches_them() {
        // Offsets come from TDLib and are passed through unmodified. The body
        // mixes a 2-unit emoji, a 5-unit ZWJ sequence and a 4-unit regional
        // indicator pair precisely so that any hand-rolled byte or char
        // arithmetic sneaking in would land on a different number.
        with_tdlib(|cid| async move {
            let content = build_text_content(
                "🚀 x <b>👩‍💻 bold</b> 🇩🇪 <i>i</i>",
                Some(ParseMode::Html),
                cid,
            )
            .await
            .expect("valid HTML must parse");
            let text = sent_text(&content);

            assert_eq!(text.text, "🚀 x 👩‍💻 bold 🇩🇪 i");
            assert_eq!(text.text.encode_utf16().count(), 22);
            let offsets: Vec<(i32, i32)> =
                text.entities.iter().map(|e| (e.offset, e.length)).collect();
            // 🚀(2) + " x "(3) = 5; "👩‍💻 bold" = 5 + 5 = 10; then " "(1), 🇩🇪(4),
            // " "(1) put the italic at 21.
            assert_eq!(offsets, vec![(5, 10), (21, 1)]);
        })
        .await;
    }

    #[tokio::test]
    async fn malformed_markup_is_a_permanent_error_not_a_tdlib_error() {
        // The variant is load-bearing: the send call maps to `TgError::TdLib`,
        // so a caller telling a permanent markup fault from a transient send
        // failure has only this to go on. Reverting it to `TgError::TdLib`
        // must fail a test.
        with_tdlib(|cid| async move {
            let err = build_text_content("<h1>x</h1>", Some(ParseMode::Html), cid)
                .await
                .expect_err("an unsupported tag must be refused");
            assert!(
                matches!(err, TgError::Other(_)),
                "markup faults must not be TgError::TdLib: {err:?}"
            );
            let msg = err.to_string();
            assert!(msg.starts_with("parse_mode HTML: "), "{msg}");
            // TDLib's own wording, quoted so the caller can act on it.
            assert!(msg.contains("Unsupported start tag"), "{msg}");
            assert!(msg.contains("nothing was sent"), "{msg}");
            assert!(
                msg.contains("retrying the same body will fail identically"),
                "{msg}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn markup_only_body_is_refused_but_whitespace_body_is_not() {
        // `<b></b>` parses `Ok` to the empty string, which TDLib would later
        // reject with an opaque error after a chat was already opened. The
        // guard turns that into a clear refusal *before* any side effect.
        //
        // The second half pins the `!text.trim().is_empty() &&` clause: a body
        // that was already whitespace before parsing is not something the markup
        // ate, so it must still go through exactly as it did before this branch.
        // Dropping that clause turns it into a refusal and only this assert says so.
        with_tdlib(|cid| async move {
            let err = build_text_content("<b></b>", Some(ParseMode::Html), cid)
                .await
                .expect_err("a markup-only body must be refused");
            let msg = err.to_string();
            assert!(msg.contains("empty after parsing markup"), "{msg}");
            assert!(msg.contains("nothing was sent"), "{msg}");

            let content = build_text_content("   ", Some(ParseMode::Html), cid)
                .await
                .expect("a whitespace body is not something the markup ate");
            assert_eq!(sent_text(&content).text, "   ");
        })
        .await;
    }

    fn voice_file(levels: Vec<u8>) -> MediaFile {
        MediaFile {
            path: std::path::PathBuf::from("/outbox/42/0/voice-note.ogg"),
            presentation: Presentation::Voice(crate::media::VoiceNote {
                duration: 42,
                levels,
            }),
        }
    }

    #[tokio::test]
    async fn a_voice_note_is_tdlibs_voice_note_with_the_callers_measures() {
        // What `sendMessage` hands TDLib for a voice file: its JSON is the
        // request's `input_message_content`, so the `@type` and the base64
        // waveform are read here as TDLib will read them.
        with_tdlib(|cid| async move {
            let contents = build_media_contents("", None, &[voice_file(vec![100; 64])], cid)
                .await
                .expect("a voice note with no caption builds");
            assert_eq!(contents.len(), 1);
            let tdlib_rs::enums::InputMessageContent::InputMessageVoiceNote(note) = &contents[0]
            else {
                panic!("expected InputMessageVoiceNote, got {:?}", contents[0]);
            };
            assert_eq!(note.duration, 42);
            assert_eq!(note.waveform, "/".repeat(52) + "/w==");
            assert!(note.caption.is_none(), "no words, no caption");
            assert!(note.self_destruct_type.is_none());

            let wire = serde_json::to_value(&contents[0]).unwrap();
            assert_eq!(wire["@type"], "inputMessageVoiceNote");
            assert_eq!(wire["voice_note"]["@type"], "inputFileLocal");
            assert_eq!(wire["voice_note"]["path"], "/outbox/42/0/voice-note.ogg");
            assert_eq!(wire["duration"], 42);
            assert_eq!(wire["waveform"], "/".repeat(52) + "/w==");
        })
        .await;
    }

    #[tokio::test]
    async fn a_voice_notes_caption_is_parsed_as_any_caption() {
        with_tdlib(|cid| async move {
            let contents = build_media_contents(
                "<b>listen</b>",
                Some(ParseMode::Html),
                &[voice_file(vec![0; 64])],
                cid,
            )
            .await
            .expect("valid HTML must parse");
            let tdlib_rs::enums::InputMessageContent::InputMessageVoiceNote(note) = &contents[0]
            else {
                panic!("expected InputMessageVoiceNote, got {:?}", contents[0]);
            };
            let caption = note.caption.as_ref().expect("the words are its caption");
            assert_eq!(caption.text, "listen");
            assert_eq!(caption.entities.len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn tdlib_reads_the_waveform_as_its_forty_bytes() {
        // `testCallBytes` is an offline request that echoes a `bytes` field:
        // TDLib decodes the base64 it is given and encodes the bytes it read
        // back, so the same string returning means TDLib took the waveform as
        // exactly the bytes we packed, as it will in `inputMessageVoiceNote`.
        with_tdlib(|cid| async move {
            let levels: Vec<u8> = (0..64).map(|i| ((i * 100 + 31) / 63) as u8).collect();
            let waveform = crate::media::VoiceNote {
                duration: 1,
                levels,
            }
            .tdlib_waveform();
            let tdlib_rs::enums::TestBytes::TestBytes(echo) =
                tdlib_rs::functions::test_call_bytes(waveform.clone(), cid)
                    .await
                    .expect("TDLib answers testCallBytes offline");
            assert_eq!(echo.value, waveform);
        })
        .await;
    }
}
