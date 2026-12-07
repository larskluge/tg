use serde::{Deserialize, Serialize};

use crate::cli::LeaveChatArgs;
use crate::client::{ChatTypeKind, TelegramClient};
use crate::error::{Refusal, Result, TgError};
use crate::output::ChatActResult;

/// Wire mirror of the `leave_chat` socket args. Closed like `delete_chat`'s
/// (`deny_unknown_fields`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaveChatRequest {
    /// The group's chat id (negative).
    pub chat_id: i64,
}

impl From<LeaveChatArgs> for LeaveChatRequest {
    fn from(args: LeaveChatArgs) -> Self {
        Self { chat_id: args.chat }
    }
}

/// Leave a basic group or a supergroup, as Telegram's "Leave group" does.
///
/// `left` once Telegram has answered. Refused, with nothing changed:
/// `not_found` for a chat TDLib does not know, `not_a_group` for a one-to-one
/// chat, a secret chat or a channel, `not_a_member` when the account has left
/// the group already or was removed (TDLib would answer ok and do nothing),
/// `refused` with TDLib's code and message when Telegram refuses.
pub async fn handle<C: TelegramClient>(client: &C, req: LeaveChatRequest) -> Result<ChatActResult> {
    let LeaveChatRequest { chat_id } = req;
    let chat = client
        .find_chat_standing(chat_id)
        .await
        .map_err(|e| TgError::Other(format!("leave_chat: reading chat {chat_id} failed: {e}")))?
        .ok_or_else(|| {
            refused(
                Refusal::NotFound,
                format!("Telegram's client here does not know chat {chat_id}"),
            )
        })?;
    if !matches!(
        chat.kind,
        ChatTypeKind::BasicGroup | ChatTypeKind::Supergroup
    ) {
        return Err(refused(
            Refusal::NotAGroup,
            format!("chat {chat_id} is no basic group or supergroup"),
        ));
    }
    if !chat.is_member {
        return Err(refused(
            Refusal::NotAMember,
            format!("the account is no member of chat {chat_id}"),
        ));
    }
    client.leave_chat(chat_id).await.map_err(|e| {
        e.from_act(
            &format!("leave_chat: Telegram did not let the account leave chat {chat_id}"),
            &format!("leave_chat: chat {chat_id}"),
        )
    })?;
    Ok(ChatActResult::left(chat_id))
}

fn refused(refusal: Refusal, why: String) -> TgError {
    TgError::Refused {
        refusal,
        message: format!("leave_chat: {why}, so nothing was changed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ChatStanding;
    use crate::client::mock::MockClient;
    use crate::error::TdLibError;

    /// A (fictional) supergroup a stranger added the account to.
    const GROUP: i64 = -1_009_876_543_210;

    fn client_with(chat_id: i64, kind: ChatTypeKind, is_member: bool) -> MockClient {
        let client = MockClient::default();
        client.standings.lock().unwrap().insert(
            chat_id,
            ChatStanding {
                kind,
                can_report_spam: true,
                is_member,
            },
        );
        client
    }

    fn left(client: &MockClient) -> Vec<i64> {
        client.left_chats.lock().unwrap().clone()
    }

    fn request(chat_id: i64) -> LeaveChatRequest {
        LeaveChatRequest { chat_id }
    }

    #[tokio::test]
    async fn leaves_a_supergroup_and_a_basic_group() {
        let basic = -4_000_111;
        for (chat_id, kind) in [
            (GROUP, ChatTypeKind::Supergroup),
            (basic, ChatTypeKind::BasicGroup),
        ] {
            let client = client_with(chat_id, kind, true);
            let result = handle(&client, request(chat_id)).await.unwrap();
            assert_eq!(result, ChatActResult::left(chat_id));
            assert_eq!(result.code, "left");
            assert_eq!(left(&client), vec![chat_id]);
        }
    }

    #[tokio::test]
    async fn a_group_left_already_is_not_a_member_and_asks_nothing() {
        let client = client_with(GROUP, ChatTypeKind::Supergroup, true);
        handle(&client, request(GROUP)).await.unwrap();
        let again = handle(&client, request(GROUP)).await.unwrap_err();
        assert_eq!(again.code(), Some("not_a_member"));
        assert!(again.to_string().contains("nothing was changed"), "{again}");
        assert_eq!(left(&client), vec![GROUP], "asked once");
    }

    #[tokio::test]
    async fn an_unknown_chat_is_not_found() {
        let client = MockClient::default();
        let err = handle(&client, request(GROUP)).await.unwrap_err();
        assert_eq!(err.code(), Some("not_found"));
        assert!(left(&client).is_empty());
    }

    #[tokio::test]
    async fn a_chat_that_is_no_group_is_refused() {
        for (chat_id, kind) in [
            (555_000_111, ChatTypeKind::Private),
            (-1_001_234_567_890, ChatTypeKind::Channel),
            (-2_000_000_001, ChatTypeKind::Other),
        ] {
            let client = client_with(chat_id, kind, true);
            let err = handle(&client, request(chat_id)).await.unwrap_err();
            assert_eq!(err.code(), Some("not_a_group"), "{kind:?}");
            assert!(left(&client).is_empty());
        }
    }

    #[tokio::test]
    async fn telegrams_refusal_passes_through_with_its_code_and_message() {
        let refusal = TdLibError {
            code: 400,
            message: "Chat is deactivated".to_string(),
        };
        let client = MockClient {
            act_refusal: Some(refusal.clone()),
            ..client_with(GROUP, ChatTypeKind::BasicGroup, true)
        };
        let err = handle(&client, request(GROUP)).await.unwrap_err();
        assert_eq!(err.code(), Some("refused"));
        assert_eq!(err.tdlib_error(), Some(&refusal));
        assert_eq!(
            err.to_string(),
            format!(
                "leave_chat: Telegram did not let the account leave chat {GROUP}: Chat is deactivated"
            )
        );
    }

    #[test]
    fn the_request_is_closed() {
        let err = serde_json::from_value::<LeaveChatRequest>(serde_json::json!({
            "chat_id": GROUP, "delete": true
        }))
        .unwrap_err();
        assert!(err.to_string().contains("unknown field `delete`"), "{err}");
    }
}
