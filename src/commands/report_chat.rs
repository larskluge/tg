use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::cli::ReportChatArgs;
use crate::client::{SpamReport, TelegramClient};
use crate::error::{Refusal, Result, TgError};
use crate::output::ChatActResult;

/// Why a chat is reported: spam alone. TDLib's `reportChat` takes no reason:
/// it reports spam from the chat's "Report spam" bar, and anything else
/// through Telegram's report menu, whose entries only their labels, in the
/// account's language, tell apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ReportReason {
    Spam,
}

/// Wire mirror of the `report_chat` socket args. Closed like `delete_chat`'s
/// (`deny_unknown_fields`): a request that changes a chat refuses an arg it
/// does not know, `message_ids` among them, instead of dropping it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportChatRequest {
    /// The chat's id: for a one-to-one chat, the other person's user id.
    pub chat_id: i64,
    pub reason: ReportReason,
}

impl From<ReportChatArgs> for ReportChatRequest {
    fn from(args: ReportChatArgs) -> Self {
        Self {
            chat_id: args.chat,
            reason: args.reason,
        }
    }
}

/// Report the chat as spam, as Telegram's "Report spam" bar does on a first
/// contact or in a group a stranger added the account to.
///
/// `reported` once Telegram took it. `not_reportable`, with nothing reported
/// and no failure, for a chat that shows no such bar, so the caller goes on
/// to block and delete. Refused: `not_found` for a chat TDLib does not know,
/// `refused` with TDLib's code and message when Telegram refuses.
pub async fn handle<C: TelegramClient>(
    client: &C,
    req: ReportChatRequest,
) -> Result<ChatActResult> {
    let ReportChatRequest {
        chat_id,
        reason: ReportReason::Spam,
    } = req;
    let chat = client
        .find_chat_standing(chat_id)
        .await
        .map_err(|e| TgError::Other(format!("report_chat: reading chat {chat_id} failed: {e}")))?
        .ok_or_else(|| TgError::Refused {
            refusal: Refusal::NotFound,
            message: format!(
                "report_chat: Telegram's client here does not know chat {chat_id}, so nothing was reported"
            ),
        })?;
    // Without the bar TDLib would go to Telegram's report menu, or, for a
    // basic group whose bar it knows, answer ok and report nothing.
    if !chat.can_report_spam {
        return Ok(ChatActResult::not_reportable(chat_id));
    }
    let report = client.report_chat_spam(chat_id).await.map_err(|e| {
        e.from_act(
            &format!("report_chat: Telegram did not report chat {chat_id}"),
            &format!("report_chat: chat {chat_id}"),
        )
    })?;
    Ok(match report {
        SpamReport::Reported => ChatActResult::reported(chat_id),
        SpamReport::MenuOffered => ChatActResult::not_reportable(chat_id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::mock::MockClient;
    use crate::client::{ChatStanding, ChatTypeKind};
    use crate::error::TdLibError;

    /// A first contact's one-to-one chat, by the (fictional) user's id.
    const STRANGER: i64 = 555_000_111;

    fn client_with(chat_id: i64, can_report_spam: bool) -> MockClient {
        let client = MockClient::default();
        client.standings.lock().unwrap().insert(
            chat_id,
            ChatStanding {
                kind: ChatTypeKind::Private,
                can_report_spam,
                is_member: true,
            },
        );
        client
    }

    fn request(chat_id: i64) -> ReportChatRequest {
        ReportChatRequest {
            chat_id,
            reason: ReportReason::Spam,
        }
    }

    fn reported(client: &MockClient) -> Vec<i64> {
        client.reported_chats.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn a_chat_with_the_bar_is_reported() {
        let client = client_with(STRANGER, true);
        let result = handle(&client, request(STRANGER)).await.unwrap();
        assert_eq!(result, ChatActResult::reported(STRANGER));
        assert_eq!(result.code, "reported");
        assert_eq!(reported(&client), vec![STRANGER]);
    }

    #[tokio::test]
    async fn a_chat_without_the_bar_is_not_reportable_and_asks_nothing() {
        let client = client_with(STRANGER, false);
        let result = handle(&client, request(STRANGER)).await.unwrap();
        assert_eq!(result, ChatActResult::not_reportable(STRANGER));
        assert_eq!(result.code, "not_reportable");
        assert!(reported(&client).is_empty());
    }

    #[tokio::test]
    async fn a_repeat_finds_the_bar_gone_and_is_not_reportable() {
        // TDLib hides the bar as it reports, so a caller that lost the first
        // answer is told nothing more is reported, and no failure.
        let client = client_with(STRANGER, true);
        handle(&client, request(STRANGER)).await.unwrap();
        let again = handle(&client, request(STRANGER)).await.unwrap();
        assert_eq!(again, ChatActResult::not_reportable(STRANGER));
        assert_eq!(reported(&client), vec![STRANGER], "asked once");
    }

    #[tokio::test]
    async fn a_bar_gone_in_the_meantime_reports_nothing() {
        let client = MockClient {
            report_offers_menu: true,
            ..client_with(STRANGER, true)
        };
        let result = handle(&client, request(STRANGER)).await.unwrap();
        assert_eq!(result, ChatActResult::not_reportable(STRANGER));
    }

    #[tokio::test]
    async fn an_unknown_chat_is_not_found() {
        let client = MockClient::default();
        let err = handle(&client, request(STRANGER)).await.unwrap_err();
        assert_eq!(err.code(), Some("not_found"));
        assert!(err.to_string().contains("nothing was reported"), "{err}");
        assert!(reported(&client).is_empty());
    }

    #[tokio::test]
    async fn telegrams_refusal_passes_through_with_its_code_and_message() {
        let refusal = TdLibError {
            code: 400,
            message: "PEER_ID_INVALID".to_string(),
        };
        let client = MockClient {
            act_refusal: Some(refusal.clone()),
            ..client_with(STRANGER, true)
        };
        let err = handle(&client, request(STRANGER)).await.unwrap_err();
        assert_eq!(err.code(), Some("refused"));
        assert_eq!(err.tdlib_error(), Some(&refusal));
        assert_eq!(
            err.to_string(),
            format!("report_chat: Telegram did not report chat {STRANGER}: PEER_ID_INVALID")
        );
    }

    #[tokio::test]
    async fn a_chat_that_cannot_be_read_is_an_error_with_no_code() {
        let client = MockClient {
            find_chat_error: Some("Invalid chat identifier specified".to_string()),
            ..MockClient::default()
        };
        let err = handle(&client, request(0)).await.unwrap_err();
        assert_eq!(err.code(), None);
        assert!(err.to_string().contains("Invalid chat identifier"), "{err}");
        assert!(reported(&client).is_empty());
    }

    #[test]
    fn the_request_is_closed_and_names_its_reason() {
        let with_ids = serde_json::from_value::<ReportChatRequest>(serde_json::json!({
            "chat_id": STRANGER, "reason": "spam", "message_ids": [1]
        }))
        .unwrap_err();
        assert!(
            with_ids.to_string().contains("unknown field `message_ids`"),
            "{with_ids}"
        );
        for args in [
            serde_json::json!({"chat_id": STRANGER}),
            serde_json::json!({"chat_id": STRANGER, "reason": "violence"}),
        ] {
            assert!(
                serde_json::from_value::<ReportChatRequest>(args.clone()).is_err(),
                "{args}"
            );
        }
    }
}
