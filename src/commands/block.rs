use serde::{Deserialize, Serialize};

use crate::cli::BlockArgs;
use crate::client::{TelegramClient, is_unknown_sender};
use crate::error::{Refusal, Result, TgError};
use crate::output::BlockResult;

/// Wire mirror of the `block` socket args. Closed like `delete_chat`'s
/// (`deny_unknown_fields`), and `block` is required: a caller says which way.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockRequest {
    /// A user's id (positive), or a supergroup's or channel's chat id
    /// (negative).
    pub sender_id: i64,
    /// `true` puts the sender on the account's main block list, `false`
    /// takes it off.
    pub block: bool,
}

impl From<BlockArgs> for BlockRequest {
    fn from(args: BlockArgs) -> Self {
        Self {
            sender_id: args.sender,
            block: !args.unblock,
        }
    }
}

/// Block the sender, as Telegram's "Block user" does, or take the block back.
///
/// `blocked` or `unblocked`, also for a sender that already was. Refused:
/// `not_found` for a sender TDLib does not know, `refused` with TDLib's code
/// and message for anything TDLib refuses (a basic group, the account itself).
pub async fn handle<C: TelegramClient>(client: &C, req: BlockRequest) -> Result<BlockResult> {
    let BlockRequest { sender_id, block } = req;
    let act = if block { "block" } else { "unblock" };
    client
        .set_message_sender_blocked(sender_id, block)
        .await
        .map_err(|e| match e.tdlib_error() {
            Some(tdlib) if is_unknown_sender(tdlib) => TgError::Refused {
                refusal: Refusal::NotFound,
                message: format!(
                    "block: Telegram's client here does not know sender {sender_id}, so nothing was changed"
                ),
            },
            _ => e.from_act(
                &format!("block: TDLib did not {act} sender {sender_id}"),
                &format!("block: sender {sender_id}"),
            ),
        })?;
    Ok(BlockResult::new(sender_id, block))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::mock::MockClient;
    use crate::error::TdLibError;

    /// A (fictional) user who wrote first.
    const STRANGER: i64 = 555_000_111;

    fn client() -> MockClient {
        MockClient {
            known_senders: vec![STRANGER],
            ..MockClient::default()
        }
    }

    fn calls(client: &MockClient) -> Vec<(i64, bool)> {
        client.block_calls.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn blocks_a_sender() {
        let client = client();
        let result = handle(
            &client,
            BlockRequest {
                sender_id: STRANGER,
                block: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(result, BlockResult::new(STRANGER, true));
        assert_eq!(result.code, "blocked");
        assert_eq!(calls(&client), vec![(STRANGER, true)]);
    }

    #[tokio::test]
    async fn unblocks_a_sender() {
        let client = client();
        let result = handle(
            &client,
            BlockRequest {
                sender_id: STRANGER,
                block: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(result.code, "unblocked");
        assert_eq!(calls(&client), vec![(STRANGER, false)]);
    }

    #[tokio::test]
    async fn an_unknown_sender_is_not_found() {
        let client = MockClient::default();
        let err = handle(
            &client,
            BlockRequest {
                sender_id: STRANGER,
                block: true,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), Some("not_found"));
        assert_eq!(err.tdlib_error(), None);
        assert!(err.to_string().contains("nothing was changed"), "{err}");
    }

    #[tokio::test]
    async fn tdlibs_refusal_passes_through_with_its_code_and_message() {
        let group = -1_009_876_543;
        let refusal = TdLibError {
            code: 400,
            message: "Basic group chats can't be blocked".to_string(),
        };
        let client = MockClient {
            known_senders: vec![group],
            act_refusal: Some(refusal.clone()),
            ..MockClient::default()
        };
        let err = handle(
            &client,
            BlockRequest {
                sender_id: group,
                block: true,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), Some("refused"));
        assert_eq!(err.tdlib_error(), Some(&refusal));
        assert_eq!(
            err.to_string(),
            format!(
                "block: TDLib did not block sender {group}: Basic group chats can't be blocked"
            )
        );
    }

    #[test]
    fn the_request_is_closed_and_says_which_way() {
        let err = serde_json::from_value::<BlockRequest>(serde_json::json!({
            "sender_id": STRANGER, "block": true, "report": true
        }))
        .unwrap_err();
        assert!(err.to_string().contains("unknown field `report`"), "{err}");
        assert!(
            serde_json::from_value::<BlockRequest>(serde_json::json!({"sender_id": STRANGER}))
                .is_err(),
            "block is required"
        );
    }
}
