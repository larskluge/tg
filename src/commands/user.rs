use serde::{Deserialize, Serialize};

use crate::cli::UserArgs;
use crate::client::{TelegramClient, is_unknown_user};
use crate::error::{Refusal, Result, TgError};
use crate::user_profile::UserProfile;

/// Wire mirror of the `user` socket args. Open like every read's.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRequest {
    pub user_id: i64,
}

impl From<UserArgs> for UserRequest {
    fn from(args: UserArgs) -> Self {
        Self {
            user_id: args.user_id,
        }
    }
}

/// One user's profile, in the shape `tg stream`'s `user_profile` event
/// carries. Refused: `not_found` for a user TDLib does not know, `refused`
/// with TDLib's code and message for anything else TDLib refuses.
pub async fn handle<C: TelegramClient>(client: &C, req: UserRequest) -> Result<UserProfile> {
    let UserRequest { user_id } = req;
    client
        .get_user(user_id)
        .await
        .map_err(|e| match e.tdlib_error() {
            Some(tdlib) if is_unknown_user(tdlib) => TgError::Refused {
                refusal: Refusal::NotFound,
                message: format!(
                    "user: Telegram's client here does not know user {user_id} ({})",
                    tdlib.message
                ),
            },
            _ => e.from_act(
                &format!("user: TDLib did not read user {user_id}"),
                &format!("user: user {user_id}"),
            ),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::mock::MockClient;
    use crate::error::TdLibError;
    use crate::serve::{RequestEnvelope, dispatch};
    use serde_json::json;

    /// A fictional user.
    const OLGA: i64 = 555_000_111;

    fn olga() -> UserProfile {
        UserProfile {
            id: OLGA,
            first_name: "Olga".to_string(),
            last_name: "Marsh".to_string(),
            usernames: vec!["olga_marsh".to_string(), "olga_m".to_string()],
            phone_number: Some("15555550147".to_string()),
        }
    }

    fn client() -> MockClient {
        MockClient {
            users: vec![olga()],
            ..MockClient::default()
        }
    }

    #[tokio::test]
    async fn returns_the_users_profile() {
        let profile = handle(&client(), UserRequest { user_id: OLGA })
            .await
            .unwrap();
        assert_eq!(profile, olga());
    }

    #[tokio::test]
    async fn a_user_tdlib_does_not_know_is_not_found() {
        let err = handle(
            &client(),
            UserRequest {
                user_id: 555_000_999,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), Some("not_found"));
        let message = err.to_string();
        assert!(message.contains("555000999"), "{message}");
        assert!(message.contains("does not know"), "{message}");
    }

    /// A client whose `getUser` TDLib refuses with `tdlib`.
    fn refusing(tdlib: TdLibError) -> MockClient {
        MockClient {
            user_refusal: Some(tdlib),
            ..client()
        }
    }

    #[tokio::test]
    async fn an_id_that_names_no_user_is_not_found_too() {
        let refusing = refusing(TdLibError {
            code: 400,
            message: "Invalid user identifier".to_string(),
        });
        let err = handle(&refusing, UserRequest { user_id: 0 })
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some("not_found"));
    }

    #[tokio::test]
    async fn any_other_refusal_keeps_tdlibs_words() {
        let tdlib = TdLibError {
            code: 500,
            message: "Request aborted".to_string(),
        };
        let err = handle(&refusing(tdlib.clone()), UserRequest { user_id: OLGA })
            .await
            .unwrap_err();
        assert_eq!(err.code(), Some("refused"));
        assert_eq!(err.tdlib_error(), Some(&tdlib));
        assert!(err.to_string().contains("Request aborted"), "{err}");
    }

    #[tokio::test]
    async fn the_socket_answers_with_the_profile_or_not_found() {
        let res = dispatch(
            &client(),
            RequestEnvelope {
                id: json!("u"),
                cmd: "user".to_string(),
                args: json!({"user_id": OLGA}),
            },
        )
        .await
        .response(std::future::pending())
        .await;
        assert!(res.ok, "{res:?}");
        assert_eq!(
            res.result.unwrap(),
            json!({
                "id": OLGA,
                "first_name": "Olga",
                "last_name": "Marsh",
                "usernames": ["olga_marsh", "olga_m"],
                "phone_number": "15555550147",
            })
        );

        let res = dispatch(
            &client(),
            RequestEnvelope {
                id: json!("v"),
                cmd: "user".to_string(),
                args: json!({"user_id": 555_000_999}),
            },
        )
        .await
        .response(std::future::pending())
        .await;
        assert!(!res.ok);
        assert_eq!(res.id, json!("v"));
        assert_eq!(res.code.as_deref(), Some("not_found"));
        assert!(res.error.unwrap().contains("555000999"));
    }

    #[test]
    fn request_reads_user_id() {
        let req: UserRequest = serde_json::from_str(r#"{"user_id": 555000111}"#).unwrap();
        assert_eq!(req.user_id, OLGA);
    }
}
