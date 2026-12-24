//! A media send once TDLib has it: TDLib uploads the files after its send call
//! has returned, so what the send comes to is known only from the updates that
//! follow. [`MediaSend`] waits for them and holds no client, so `tg serve`
//! answers other requests meanwhile (docs/architecture/sending.md).

use std::future::Future;
use std::sync::{Mutex, MutexGuard};

use tdlib_rs::enums::{AuthorizationState, Update};
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant, sleep_until};

use crate::client::reply_in_chat;
use crate::error::{Result, TgError};
use crate::media::MediaFile;
use crate::output::{
    DeliveredElement, FailedElement, MediaElements, PartialSendResult, SendResult,
};

/// Seconds a media send is given for everything but its size: TDLib reading
/// the files, the link coming up, Telegram's answer.
const BUDGET_BASE_SECS: u64 = 300;

/// The slowest upload a media send's budget allows for, in bytes a second.
const UPLOAD_FLOOR_BYTES_PER_SEC: u64 = 500_000;

/// How long a media send of `files` waits for Telegram to confirm all of them,
/// from the moment TDLib has taken them. It bounds an upload over the server's
/// link, so it grows with the files' size. Postmaster waits for `tg serve`'s
/// answer by the same formula, plus a margin.
fn budget(files: &[MediaFile]) -> Duration {
    let bytes: u64 = files.iter().map(|file| file.size).sum();
    Duration::from_secs(BUDGET_BASE_SECS + bytes.div_ceil(UPLOAD_FLOOR_BYTES_PER_SEC))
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

/// The names the recipient sees, in the request's order.
fn names(files: &[MediaFile]) -> Vec<String> {
    files.iter().map(MediaFile::display_name).collect()
}

/// How an element is named to a human: `files[1] ('chart.png')`.
pub fn element_label(index: usize, name: &str) -> String {
    format!("files[{index}] ('{name}')")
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
/// disagree. `names` is parallel to `states`.
fn incomplete_send_error(
    head: String,
    states: &[ElementState],
    names: &[String],
    chat_id: i64,
) -> TgError {
    let elements = summarise(states);
    let mut parts = vec![head];

    let clause = |label: &str, which: Vec<String>| format!("{label}: {}", which.join(", "));
    let label = |index: usize| element_label(index, &names[index]);

    if !elements.delivered.is_empty() {
        let which = elements
            .delivered
            .iter()
            .map(|d| format!("{} as message {}", label(d.index), d.message_id))
            .collect();
        parts.push(clause("ALREADY DELIVERED, do not resend", which));
    }
    if !elements.failed.is_empty() {
        let which = elements
            .failed
            .iter()
            .map(|f| format!("{}: {}", label(f.index), f.error))
            .collect();
        parts.push(clause("not delivered, safe to resend", which));
    }
    if !elements.unconfirmed.is_empty() {
        let which = elements.unconfirmed.iter().map(|i| label(*i)).collect();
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

/// The error of an album TDLib took only in part: the first `queued` elements
/// are uploading with nothing confirmed either way, and the rest, never queued
/// at all, failed with `reason`. `head` says how the album came apart.
pub fn partly_queued_error(
    head: String,
    queued: usize,
    reason: &str,
    files: &[MediaFile],
    chat_id: i64,
) -> TgError {
    let states: Vec<ElementState> = (0..files.len())
        .map(|i| {
            if i < queued {
                ElementState::Pending
            } else {
                ElementState::Failed(reason.to_string())
            }
        })
        .collect();
    incomplete_send_error(head, &states, &names(files), chat_id)
}

/// What a TDLib update says about one queued message.
#[derive(Debug, Clone, PartialEq)]
struct SendOutcome {
    /// The temporary id the message was queued under.
    old_message_id: i64,
    /// `Err` carries Telegram's reason.
    result: std::result::Result<Accepted, String>,
}

/// A message as the SERVER accepted it.
#[derive(Debug, Clone, PartialEq)]
struct Accepted {
    message_id: i64,
    chat_id: i64,
    /// The message it replies to, if any. Read from the confirmation, not the
    /// queued copy, because a reply TDLib queued can be dropped by the time the
    /// upload lands.
    reply_to: Option<i64>,
}

/// Read a send confirmation out of a TDLib update, or `None` for the updates
/// that say nothing about a send.
fn send_outcome(update: &Update) -> Option<SendOutcome> {
    match update {
        Update::MessageSendSucceeded(u) => Some(SendOutcome {
            old_message_id: u.old_message_id,
            result: Ok(Accepted {
                message_id: u.message.id,
                chat_id: u.message.chat_id,
                reply_to: reply_in_chat(u.message.chat_id, u.message.reply_to.as_ref()),
            }),
        }),
        Update::MessageSendFailed(u) => Some(SendOutcome {
            old_message_id: u.old_message_id,
            result: Err(u.error.message.clone()),
        }),
        _ => None,
    }
}

/// The way of a send's outcome from TDLib to every media send still waiting:
/// each has a queue of its own, holding outcomes and nothing else.
///
/// Not the channel all of TDLib's updates are broadcast on. That one drops the
/// oldest for a receiver that falls behind, and a wait may last more than an
/// hour, through every burst of updates other requests bring on: one
/// confirmation lost there would leave a delivered file unconfirmed.
#[derive(Default)]
pub struct SendOutcomes {
    waiting: Mutex<Vec<mpsc::UnboundedSender<SendOutcome>>>,
}

impl SendOutcomes {
    /// Take note of one update, from TDLib's receive loop. Once TDLib has
    /// closed there is no outcome to come, and every wait ends.
    pub fn note(&self, update: &Update) {
        if let Update::AuthorizationState(state) = update
            && state.authorization_state == AuthorizationState::Closed
        {
            self.lock().clear();
        } else if let Some(outcome) = send_outcome(update) {
            // A send that is no longer waited for has dropped its queue.
            self.lock()
                .retain(|send| send.send(outcome.clone()).is_ok());
        }
    }

    fn subscribe(&self) -> mpsc::UnboundedReceiver<SendOutcome> {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.lock().push(sender);
        receiver
    }

    fn lock(&self) -> MutexGuard<'_, Vec<mpsc::UnboundedSender<SendOutcome>>> {
        // The list holds no invariant a panic elsewhere could break.
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What is known of a media send so far.
struct Tally {
    states: Vec<ElementState>,
    /// The chat asked for, until a confirmation names the one it went to.
    chat_id: i64,
    /// Which element's confirmation `chat_id` came from. An album's elements
    /// share a chat, but the lowest index wins so that a partial whose first
    /// element failed still reports the chat Telegram named.
    chat_id_from: Option<usize>,
    /// What the first element — the one carrying the caption, the one a reader
    /// sees as the reply — replies to, as the server accepted it.
    first_reply_to: Option<i64>,
}

impl Tally {
    fn new(count: usize, chat_id: i64) -> Self {
        Self {
            states: vec![ElementState::Pending; count],
            chat_id,
            chat_id_from: None,
            first_reply_to: None,
        }
    }

    /// How many elements have no outcome yet.
    fn outstanding(&self) -> usize {
        self.states
            .iter()
            .filter(|state| **state == ElementState::Pending)
            .count()
    }

    /// Take the outcome of element `index`. TDLib announces one per message but
    /// is free to re-announce it, so the first one wins.
    fn settle(&mut self, index: usize, result: std::result::Result<Accepted, String>) {
        if self.states[index] != ElementState::Pending {
            return;
        }
        self.states[index] = match result {
            Ok(accepted) => {
                if self.chat_id_from.is_none_or(|seen| index < seen) {
                    self.chat_id = accepted.chat_id;
                    self.chat_id_from = Some(index);
                }
                if index == 0 {
                    self.first_reply_to = accepted.reply_to;
                }
                ElementState::Delivered(accepted.message_id)
            }
            Err(error) => ElementState::Failed(error),
        };
    }
}

/// A media send TDLib has taken and Telegram has not confirmed yet. It needs
/// the client no more: [`MediaSend::confirmed`] waits on its own.
pub struct MediaSend {
    outcomes: mpsc::UnboundedReceiver<SendOutcome>,
    /// TDLib's temporary id of each element's message, in the request's order.
    pending: Vec<i64>,
    /// Parallel to `pending`: the file names the prose names.
    names: Vec<String>,
    chat_id: i64,
    /// The reply that was ASKED for.
    reply_to: Option<i64>,
    budget: Duration,
    /// When `budget` runs out.
    deadline: Instant,
}

impl MediaSend {
    /// Hand `files` to TDLib through `queue`, which answers with the temporary
    /// id of each one's message. Listening starts before `queue` does, so a
    /// confirmation is not missed however soon it comes.
    pub async fn begin(
        outcomes: &SendOutcomes,
        files: &[MediaFile],
        chat_id: i64,
        reply_to: Option<i64>,
        queue: impl Future<Output = Result<Vec<i64>>>,
    ) -> Result<Self> {
        let outcomes = outcomes.subscribe();
        let pending = queue.await?;
        let budget = budget(files);
        Ok(Self {
            outcomes,
            pending,
            names: names(files),
            chat_id,
            reply_to,
            budget,
            deadline: Instant::now() + budget,
        })
    }

    /// Wait until Telegram has resolved EVERY queued element, then report the
    /// whole picture: the first element's real id on a clean send, or an error
    /// that still names what was delivered. The wait ends early, with what is
    /// known by then, when `stop` resolves.
    ///
    /// This is the media send's whole contract with its caller, and it differs
    /// from the text path on purpose. A local file is uploaded *after*
    /// `sendMessage` returns, so the pending message id the call hands back
    /// means only "TDLib accepted the job". Returning Ok with that id on a
    /// timeout — what the text path does — reports a delivery that may never
    /// happen, and a caller that records the id has already filed the send as
    /// done. So an Ok here means every element confirmed, never a temporary id.
    ///
    /// **A failure does not return early.** An album is N independent messages
    /// with N independent confirmations: the first `MessageSendFailed` says
    /// nothing about the elements still uploading, and abandoning the wait
    /// there would report a flat failure for a send whose other elements then
    /// arrive — so the caller's retry would deliver them a second time. The
    /// loop therefore keeps waiting until every element is resolved or the wait
    /// ends, and reports all three classes (see [`incomplete_send_error`]).
    pub async fn confirmed(mut self, stop: impl Future<Output = ()>) -> Result<SendResult> {
        let total = self.pending.len();
        let mut tally = Tally::new(total, self.chat_id);

        tokio::pin!(stop);
        while tally.outstanding() > 0 {
            // Outcomes first, so that none already here is called unconfirmed.
            let outcome = tokio::select! {
                biased;
                outcome = self.outcomes.recv() => outcome.ok_or("when TDLib closed".to_string()),
                () = &mut stop => Err("when tg was stopped".to_string()),
                () = sleep_until(self.deadline) => Err(format!("after {}s", self.budget.as_secs())),
            };
            match outcome {
                Ok(SendOutcome {
                    old_message_id,
                    result,
                }) => {
                    // An outcome of nobody here is another send's.
                    if let Some(i) = self.pending.iter().position(|id| *id == old_message_id) {
                        tally.settle(i, result);
                    }
                }
                Err(ended) => {
                    let head = format!(
                        "send: {} of {total} file(s) were still uploading {ended}",
                        tally.outstanding()
                    );
                    return Err(self.incomplete(head, &tally));
                }
            }
        }

        let elements = summarise(&tally.states);
        if !elements.failed.is_empty() {
            let head = format!(
                "send: {} of {total} file(s) were not delivered",
                elements.failed.len()
            );
            return Err(self.incomplete(head, &tally));
        }

        // The album's first message is the one carrying the caption, so its id
        // is the one a caller records for the send as a whole.
        let Some(first) = elements.delivered.first() else {
            return Err(TgError::Other(
                "send: nothing to confirm; a media send carries at least one file".to_string(),
            ));
        };

        Ok(SendResult {
            message_id: first.message_id,
            chat_id: tally.chat_id,
            // Confirmed from the server-accepted first element, never the
            // queued copy: the upload can take an hour, and a reply dropped in
            // that window must read as unconfirmed.
            reply_to_message_id: self
                .reply_to
                .filter(|asked| tally.first_reply_to == Some(*asked)),
            elements: Some(elements),
        })
    }

    fn incomplete(&self, head: String, tally: &Tally) -> TgError {
        incomplete_send_error(head, &tally.states, &self.names, tally.chat_id)
    }
}

#[cfg(test)]
pub mod fixtures {
    use super::*;

    /// The update that confirms the message queued as `old_message_id`.
    pub fn delivered(old_message_id: i64, message_id: i64, chat_id: i64) -> Update {
        delivered_replying(old_message_id, message_id, chat_id, None)
    }

    /// [`delivered`], the accepted message replying to `reply_to` in its chat.
    pub fn delivered_replying(
        old_message_id: i64,
        message_id: i64,
        chat_id: i64,
        reply_to: Option<i64>,
    ) -> Update {
        let mut message = tdlib_message(message_id, chat_id);
        message.reply_to = reply_to.map(|message_id| {
            tdlib_rs::enums::MessageReplyTo::Message(tdlib_rs::types::MessageReplyToMessage {
                chat_id,
                message_id,
                ..Default::default()
            })
        });
        Update::MessageSendSucceeded(tdlib_rs::types::UpdateMessageSendSucceeded {
            message,
            old_message_id,
        })
    }

    /// The update that fails the message queued as `old_message_id`.
    pub fn failed(old_message_id: i64, chat_id: i64, error: &str) -> Update {
        Update::MessageSendFailed(tdlib_rs::types::UpdateMessageSendFailed {
            message: tdlib_message(old_message_id + 1, chat_id),
            old_message_id,
            error: tdlib_rs::types::Error {
                code: 400,
                message: error.to_string(),
            },
        })
    }

    /// The last update there is of a TDLib client.
    pub fn closed() -> Update {
        Update::AuthorizationState(tdlib_rs::types::UpdateAuthorizationState {
            authorization_state: AuthorizationState::Closed,
        })
    }

    fn tdlib_message(id: i64, chat_id: i64) -> tdlib_rs::types::Message {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "sender_id": {"@type": "messageSenderUser", "user_id": 555_000_111},
            "chat_id": chat_id,
            "is_outgoing": true,
            "is_pinned": false,
            "is_from_offline": false,
            "can_be_saved": true,
            "has_timestamped_media": false,
            "is_channel_post": false,
            "is_paid_star_suggested_post": false,
            "is_paid_ton_suggested_post": false,
            "contains_unread_mention": false,
            "date": 1_790_000_000,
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
            "content": {"@type": "messageUnsupported"},
        }))
        .expect("fixture is a valid TDLib message")
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{closed, delivered, delivered_replying, failed};
    use super::*;
    use crate::media::{MAX_FILE_BYTES, Presentation, VoiceNote};

    /// The chat a test sends to, and the one its confirmations name.
    const ASKED: i64 = 7;
    const CHAT: i64 = 42;

    /// `count` documents of a size whose budget is 301 s for each one alone.
    fn files(count: usize) -> Vec<MediaFile> {
        (0..count)
            .map(|i| MediaFile {
                path: format!("/outbox/42/{i}/f{i}.pdf").into(),
                size: 5,
                presentation: Presentation::File,
            })
            .collect()
    }

    /// Hand one file for each of `pending`, its message's temporary id, to a
    /// TDLib that takes them all.
    async fn begin(outcomes: &SendOutcomes, pending: &[i64], reply_to: Option<i64>) -> MediaSend {
        let queue = async { Ok(pending.to_vec()) };
        MediaSend::begin(outcomes, &files(pending.len()), ASKED, reply_to, queue)
            .await
            .unwrap()
    }

    /// Wait for a send whose outcomes TDLib announces as `updates`, for as long
    /// as its budget lasts. On paused time, which goes on by itself once
    /// nothing else can.
    async fn await_updates(updates: Vec<Update>, pending: &[i64]) -> Result<SendResult> {
        await_reply(updates, pending, None).await
    }

    async fn await_reply(
        updates: Vec<Update>,
        pending: &[i64],
        reply_to: Option<i64>,
    ) -> Result<SendResult> {
        let outcomes = SendOutcomes::default();
        let send = begin(&outcomes, pending, reply_to).await;
        for update in &updates {
            outcomes.note(update);
        }
        send.confirmed(std::future::pending()).await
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

    #[test]
    fn the_budget_grows_with_the_files_bytes_together() {
        let seconds = |sizes: &[u64], presentation: Presentation| {
            let files: Vec<MediaFile> = sizes
                .iter()
                .map(|size| MediaFile {
                    size: *size,
                    path: "/outbox/42/0/f.bin".into(),
                    presentation: presentation.clone(),
                })
                .collect();
            budget(&files).as_secs()
        };
        // One file: 300 s, and a second for every 500,000 bytes begun.
        assert_eq!(seconds(&[500_000], Presentation::File), 301);
        assert_eq!(seconds(&[500_001], Presentation::File), 302);
        assert_eq!(seconds(&[1_000_000_000], Presentation::File), 2_300);
        assert_eq!(seconds(&[MAX_FILE_BYTES], Presentation::File), 4_495);
        // An album, by what its files come to together, not each rounded up.
        assert_eq!(
            seconds(&[1_000_000, 1_500_000, 250_000], Presentation::File),
            306
        );
        // A voice note, like any file.
        let voice = Presentation::Voice(VoiceNote {
            duration: 42,
            levels: vec![0; 64],
        });
        assert_eq!(seconds(&[2_000_000], voice), 304);
    }

    #[tokio::test(start_paused = true)]
    async fn a_confirmation_that_comes_before_the_wait_begins_is_not_missed() {
        // TDLib may confirm before its send call has even been answered.
        let outcomes = SendOutcomes::default();
        let queue = async {
            outcomes.note(&delivered(-1, 900, CHAT));
            Ok(vec![-1])
        };
        let send = MediaSend::begin(&outcomes, &files(1), ASKED, None, queue)
            .await
            .unwrap();
        let sent = send.confirmed(std::future::pending()).await.unwrap();
        assert_eq!(sent.message_id, 900);
    }

    #[tokio::test]
    async fn two_sends_at_once_each_get_their_own_outcome() {
        let outcomes = SendOutcomes::default();
        let first = begin(&outcomes, &[-1], None).await;
        let second = begin(&outcomes, &[-2], None).await;
        // The one begun last ends first.
        outcomes.note(&failed(-2, CHAT, "FILE_PARTS_INVALID"));
        outcomes.note(&delivered(-1, 900, CHAT));

        let (first, second) = tokio::join!(
            first.confirmed(std::future::pending()),
            second.confirmed(std::future::pending())
        );
        assert_eq!(first.unwrap().message_id, 900);
        let partial = partial_of(&second.unwrap_err());
        assert_eq!(partial.elements.failed[0].error, "FILE_PARTS_INVALID");
        assert!(partial.elements.delivered.is_empty());
    }

    #[tokio::test]
    async fn no_confirmation_is_lost_however_much_else_comes_before_it() {
        // The wait may be held up through a burst far longer than the broadcast
        // channel of all updates holds.
        let mut updates: Vec<Update> = (0..5_000).map(|i| delivered(-10 - i, 1, ASKED)).collect();
        updates.push(delivered(-1, 900, CHAT));
        let sent = await_updates(updates, &[-1]).await.unwrap();
        assert_eq!(sent.message_id, 900);
    }

    #[tokio::test]
    async fn a_send_no_longer_waited_for_is_let_go_of() {
        let outcomes = SendOutcomes::default();
        drop(begin(&outcomes, &[-1], None).await);
        let waiting = begin(&outcomes, &[-2], None).await;
        outcomes.note(&delivered(-1, 900, CHAT));
        assert_eq!(outcomes.lock().len(), 1);
        drop(waiting);
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_ends_when_the_budget_runs_out_and_the_outcome_is_unknown() {
        let outcomes = SendOutcomes::default();
        let mut files = files(1);
        files[0].size = 1_000_000_000;
        let send = MediaSend::begin(&outcomes, &files, ASKED, None, async { Ok(vec![-1]) })
            .await
            .unwrap();
        let begun = Instant::now();
        let err = send.confirmed(std::future::pending()).await.unwrap_err();
        assert_eq!(begun.elapsed().as_secs(), 2_300);
        assert_eq!(
            err.to_string(),
            "send: 1 of 1 file(s) were still uploading after 2300s; still unconfirmed and may yet be delivered — check the chat before resending: files[0] ('f0.pdf')"
        );
        let partial = partial_of(&err);
        assert_eq!(partial.chat_id, ASKED);
        assert_eq!(partial.elements.unconfirmed, vec![0]);
        assert_covers(&partial.elements, 1);
    }

    #[tokio::test]
    async fn a_wait_cut_short_says_what_was_delivered_and_that_the_rest_is_unknown() {
        let outcomes = SendOutcomes::default();
        let send = begin(&outcomes, &[-1, -2], None).await;
        outcomes.note(&delivered(-1, 900, CHAT));
        // What had come by then is counted, though the stop is there too.
        let err = send.confirmed(std::future::ready(())).await.unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("1 of 2 file(s) were still uploading when tg was stopped"),
            "{text}"
        );
        let partial = partial_of(&err);
        assert_eq!(partial.elements.delivered.len(), 1);
        assert_eq!(partial.elements.unconfirmed, vec![1]);
    }

    #[tokio::test]
    async fn the_wait_ends_when_tdlib_closes() {
        // No outcome can come any more. A closed TDLib is as much a partial
        // outcome as a deadline: the element already confirmed stays confirmed.
        let err = await_updates(vec![delivered(-1, 900, CHAT), closed()], &[-1, -2])
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("1 of 2 file(s) were still uploading when TDLib closed"),
            "{text}"
        );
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

    #[test]
    fn an_album_taken_in_part_reports_the_queued_elements_as_unconfirmed() {
        // TDLib took 0 and 1 and refused 2. The two it took are uploading:
        // calling them failed would invite a resend of files that may yet
        // arrive, and calling the refused one unconfirmed would leave a caller
        // afraid to resend the one element it safely can.
        let err = partly_queued_error(
            "send: TDLib queued 2 of 4 album element(s)".to_string(),
            2,
            "TDLib never queued this element",
            &files(4),
            CHAT,
        );
        let partial = partial_of(&err);
        assert_eq!(partial.chat_id, CHAT);
        assert_eq!(partial.elements.unconfirmed, vec![0, 1]);
        assert_eq!(
            partial
                .elements
                .failed
                .iter()
                .map(|f| f.index)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        assert!(partial.elements.delivered.is_empty());
        assert_covers(&partial.elements, 4);
    }

    #[tokio::test(start_paused = true)]
    async fn media_wait_reports_the_reply_the_server_accepted_on_the_first_element() {
        const ASKED_REPLY: Option<i64> = Some(918 << 20);
        // The reply is read off the ACCEPTED first element — the caption carrier —
        // whatever the other elements say, and in whatever order they confirm.
        let res = await_reply(
            vec![
                delivered_replying(-2, 901, CHAT, None),
                delivered_replying(-1, 900, CHAT, ASKED_REPLY),
            ],
            &[-1, -2],
            ASKED_REPLY,
        )
        .await
        .unwrap();
        assert_eq!(res.reply_to_message_id, ASKED_REPLY);

        // A first element the server accepted UNTHREADED reports no reply, even
        // though a later element kept one: the reader sees the first as the reply.
        let res = await_reply(
            vec![
                delivered_replying(-1, 900, CHAT, None),
                delivered_replying(-2, 901, CHAT, ASKED_REPLY),
            ],
            &[-1, -2],
            ASKED_REPLY,
        )
        .await
        .unwrap();
        assert_eq!(res.reply_to_message_id, None);

        // A re-announced confirmation does not overwrite the first one.
        let res = await_reply(
            vec![
                delivered_replying(-1, 900, CHAT, None),
                delivered_replying(-1, 900, CHAT, ASKED_REPLY),
            ],
            &[-1],
            ASKED_REPLY,
        )
        .await
        .unwrap();
        assert_eq!(res.reply_to_message_id, None);
    }

    #[tokio::test(start_paused = true)]
    async fn media_wait_returns_the_first_elements_real_id() {
        // An album's caption is on its first element, so that is the id a
        // caller records — and it must be the confirmed one, not the temporary.
        // Confirmations arrive in reverse, because TDLib uploads in parallel
        // and the record is indexed by the caller's `files` order, not arrival.
        let res = await_updates(
            vec![delivered(-2, 901, CHAT), delivered(-1, 900, CHAT)],
            &[-1, -2],
        )
        .await
        .unwrap();
        assert_eq!(res.message_id, 900);
        assert_eq!(res.chat_id, CHAT);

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

    #[tokio::test(start_paused = true)]
    async fn media_wait_requires_every_element_to_be_confirmed() {
        // One of two confirmed is not a sent album. The deadline expiring with
        // an element outstanding is an ERROR — never an Ok with a temporary id,
        // which is the whole difference from the text path.
        //
        // But the element that WAS confirmed is in the recipient's chat, and
        // the failure has to say so: a caller that reads this as "nothing
        // arrived" resends both files and the recipient keeps the first twice.
        let err = await_updates(vec![delivered(-1, 900, CHAT)], &[-1, -2])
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
        assert_eq!(partial.chat_id, CHAT);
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

    #[tokio::test(start_paused = true)]
    async fn media_wait_reports_which_element_failed() {
        let err = await_updates(
            vec![
                delivered(-1, 900, CHAT),
                failed(-2, CHAT, "PHOTO_INVALID_DIMENSIONS"),
            ],
            &[-1, -2],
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

    #[tokio::test(start_paused = true)]
    async fn media_wait_keeps_waiting_after_the_first_failure() {
        // The defect, as a test. Element 1 fails BEFORE element 0 is confirmed;
        // returning at the failure abandons element 0 while TDLib is still
        // uploading it, so the caller is told the send failed, retries the whole
        // album, and the recipient gets element 0 twice. The wait must run until
        // every element is resolved.
        let err = await_updates(
            vec![
                failed(-2, CHAT, "PHOTO_INVALID_DIMENSIONS"),
                delivered(-1, 900, CHAT),
            ],
            &[-1, -2],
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

    #[tokio::test(start_paused = true)]
    async fn media_wait_reports_every_class_at_once() {
        // Three elements, three outcomes: delivered, failed, and left
        // uploading when the deadline expires. Each calls for a different
        // action, so each has to be named separately — "2 of 3 failed" would
        // hide that one of the two is safe to resend and the other is not.
        let err = await_updates(
            vec![
                delivered(-1, 900, CHAT),
                failed(-2, CHAT, "FILE_PARTS_INVALID"),
            ],
            &[-1, -2, -3],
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

    #[tokio::test(start_paused = true)]
    async fn media_wait_reports_the_chat_even_when_the_first_element_failed() {
        // `chat_id` comes from a confirmation, and the first element is the one
        // that normally supplies it. When that element is the one that failed,
        // the record must still name the chat Telegram confirmed the others in.
        let err = await_updates(
            vec![
                failed(-1, CHAT, "PHOTO_INVALID_DIMENSIONS"),
                delivered(-2, 901, CHAT),
            ],
            &[-1, -2],
        )
        .await
        .unwrap_err();
        let partial = partial_of(&err);
        assert_eq!(partial.chat_id, CHAT);
        assert_eq!(
            partial.elements.delivered,
            vec![DeliveredElement {
                index: 1,
                message_id: 901
            }]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn media_wait_ignores_confirmations_for_other_messages() {
        // Another caller's send must not confirm ours — and must not make the
        // loop return early either.
        let err = await_updates(vec![delivered(-99, 1, 1)], &[-1])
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

    #[tokio::test(start_paused = true)]
    async fn media_wait_counts_a_repeated_failure_once() {
        // The `Delivered` half of this is `media_wait_tolerates_a_repeated_
        // confirmation`; a re-announced FAILURE must not decrement the
        // outstanding count twice either, which would end the wait with the
        // other element still in flight and report it as failed.
        let err = await_updates(
            vec![
                failed(-1, CHAT, "PHOTO_INVALID_DIMENSIONS"),
                failed(-1, CHAT, "PHOTO_INVALID_DIMENSIONS"),
            ],
            &[-1, -2],
        )
        .await
        .unwrap_err();
        let partial = partial_of(&err);
        assert_eq!(partial.elements.failed.len(), 1);
        assert_eq!(partial.elements.unconfirmed, vec![1]);
        assert_covers(&partial.elements, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn media_wait_tolerates_a_repeated_confirmation() {
        // TDLib is free to re-announce; counting the same element twice would
        // underflow the outstanding count.
        let res = await_updates(
            vec![
                delivered(-1, 900, CHAT),
                delivered(-1, 900, CHAT),
                delivered(-2, 901, CHAT),
            ],
            &[-1, -2],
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
}
