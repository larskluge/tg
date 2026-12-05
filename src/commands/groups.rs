use serde::{Deserialize, Serialize};

use crate::cli::GroupsArgs;
use crate::client::{ChatScope, TelegramClient};
use crate::error::Result;
use crate::output::ChatInfo;

fn default_limit() -> i32 {
    50
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupsRequest {
    #[serde(default = "default_limit")]
    pub limit: i32,
    /// Every group and channel, Main and Archive, with no limit (`limit` is
    /// not read), `archived` on each row. Left out when false, so a default
    /// request reads as it always has.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
}

impl GroupsRequest {
    pub fn scope(&self) -> ChatScope {
        ChatScope::of(self.all, self.limit)
    }
}

impl Default for GroupsRequest {
    fn default() -> Self {
        Self {
            limit: default_limit(),
            all: false,
        }
    }
}

impl From<GroupsArgs> for GroupsRequest {
    fn from(args: GroupsArgs) -> Self {
        Self {
            limit: args.limit,
            all: args.all,
        }
    }
}

pub async fn list_groups<C: TelegramClient>(client: &C, scope: ChatScope) -> Result<Vec<ChatInfo>> {
    client.get_groups(scope).await
}

pub async fn handle<C: TelegramClient>(client: &C, req: GroupsRequest) -> Result<Vec<ChatInfo>> {
    list_groups(client, req.scope()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::mock::MockClient;

    #[tokio::test]
    async fn list_groups_returns_groups_and_marks_the_channel() {
        let client = MockClient::default();
        let groups = list_groups(&client, ChatScope::Main { limit: 50 })
            .await
            .unwrap();
        let marks: Vec<(&str, bool)> = groups
            .iter()
            .map(|g| (g.name.as_str(), g.is_channel))
            .collect();
        assert_eq!(marks, vec![("Family Chat", false), ("Town Feed", true)]);
    }

    #[tokio::test]
    async fn handle_uses_request_limit() {
        let client = MockClient::default();
        let groups = handle(
            &client,
            GroupsRequest {
                limit: 1,
                all: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(groups.len(), 1);
    }

    #[tokio::test]
    async fn handle_all_lists_archive_too_and_ignores_the_limit() {
        let client = MockClient::default();
        let groups = handle(
            &client,
            GroupsRequest {
                limit: 1,
                all: true,
            },
        )
        .await
        .unwrap();
        let marks: Vec<(i64, Option<bool>)> = groups.iter().map(|g| (g.id, g.archived)).collect();
        assert_eq!(
            marks,
            vec![
                (100, Some(false)),
                (-1001234567890, Some(false)),
                (101, Some(true))
            ]
        );
    }

    #[test]
    fn request_with_all_asks_for_every_group() {
        let req: GroupsRequest = serde_json::from_str(r#"{"all": true}"#).unwrap();
        assert_eq!(req.scope(), ChatScope::All);
        let req: GroupsRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(req.scope(), ChatScope::Main { limit: 50 });
    }

    #[test]
    fn a_default_request_is_sent_as_before() {
        assert_eq!(
            serde_json::to_value(GroupsRequest::default()).unwrap(),
            serde_json::json!({"limit": 50})
        );
    }
}
