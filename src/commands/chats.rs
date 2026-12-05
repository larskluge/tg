use serde::{Deserialize, Serialize};

use crate::cli::ChatsArgs;
use crate::client::{ChatScope, TelegramClient};
use crate::error::Result;
use crate::output::ChatInfo;

fn default_limit() -> i32 {
    50
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatsRequest {
    #[serde(default = "default_limit")]
    pub limit: i32,
    /// Every private chat, Main and Archive, with no limit (`limit` is not
    /// read), `archived` on each row. Left out when false, so a default
    /// request reads as it always has.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
}

impl ChatsRequest {
    pub fn scope(&self) -> ChatScope {
        ChatScope::of(self.all, self.limit)
    }
}

impl Default for ChatsRequest {
    fn default() -> Self {
        Self {
            limit: default_limit(),
            all: false,
        }
    }
}

impl From<ChatsArgs> for ChatsRequest {
    fn from(args: ChatsArgs) -> Self {
        Self {
            limit: args.limit,
            all: args.all,
        }
    }
}

pub async fn list_chats<C: TelegramClient>(client: &C, scope: ChatScope) -> Result<Vec<ChatInfo>> {
    client.get_chats(scope).await
}

pub async fn handle<C: TelegramClient>(client: &C, req: ChatsRequest) -> Result<Vec<ChatInfo>> {
    list_chats(client, req.scope()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::mock::MockClient;

    #[tokio::test]
    async fn list_chats_returns_chats() {
        let client = MockClient::default();
        let chats = list_chats(&client, ChatScope::Main { limit: 50 })
            .await
            .unwrap();
        assert_eq!(chats.len(), 2);
        assert_eq!(chats[0].name, "John Doe");
    }

    #[tokio::test]
    async fn list_chats_respects_limit() {
        let client = MockClient::default();
        let chats = list_chats(&client, ChatScope::Main { limit: 1 })
            .await
            .unwrap();
        assert_eq!(chats.len(), 1);
    }

    #[tokio::test]
    async fn handle_uses_request_limit() {
        let client = MockClient::default();
        let chats = handle(
            &client,
            ChatsRequest {
                limit: 1,
                all: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(chats.len(), 1);
    }

    #[tokio::test]
    async fn handle_all_lists_archive_too_and_ignores_the_limit() {
        let client = MockClient::default();
        let chats = handle(
            &client,
            ChatsRequest {
                limit: 1,
                all: true,
            },
        )
        .await
        .unwrap();
        let marks: Vec<(i64, Option<bool>)> = chats.iter().map(|c| (c.id, c.archived)).collect();
        assert_eq!(
            marks,
            vec![(1, Some(false)), (2, Some(false)), (3, Some(true))]
        );
    }

    #[test]
    fn request_default_limit_is_50() {
        assert_eq!(ChatsRequest::default().limit, 50);
    }

    #[test]
    fn request_deserializes_with_missing_limit() {
        let req: ChatsRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(req.limit, 50);
        assert_eq!(req.scope(), ChatScope::Main { limit: 50 });
    }

    #[test]
    fn request_with_all_asks_for_every_chat() {
        let req: ChatsRequest = serde_json::from_str(r#"{"all": true}"#).unwrap();
        assert_eq!(req.scope(), ChatScope::All);
    }

    #[test]
    fn a_default_request_is_sent_as_before() {
        assert_eq!(
            serde_json::to_value(ChatsRequest::default()).unwrap(),
            serde_json::json!({"limit": 50})
        );
    }
}
