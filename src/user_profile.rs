//! A Telegram user's profile as the user set it: name, usernames and, where
//! Telegram shares it with this account, phone number. One shape for `tg
//! user`'s answer and `tg stream`'s `user_profile` event, so a consumer has
//! one parser; [`UserProfile::from_user`] is the one reader of TDLib's `user`
//! for it.

use serde::{Deserialize, Serialize};

use crate::output::PlainText;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserProfile {
    pub id: i64,
    /// Empty for a deleted account.
    pub first_name: String,
    /// Empty when the user set none.
    pub last_name: String,
    /// The active usernames, in TDLib's order: the first is the one Telegram
    /// shows. Always present, `[]` when there are none, so a consumer sees a
    /// username dropped.
    pub usernames: Vec<String>,
    /// Absent, never empty, where Telegram does not share it with this
    /// account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone_number: Option<String>,
}

impl UserProfile {
    pub fn from_user(user: &tdlib_rs::types::User) -> Self {
        Self {
            id: user.id,
            first_name: user.first_name.clone(),
            last_name: user.last_name.clone(),
            usernames: user
                .usernames
                .as_ref()
                .map(|u| u.active_usernames.clone())
                .unwrap_or_default(),
            phone_number: Some(user.phone_number.clone()).filter(|p| !p.is_empty()),
        }
    }
}

impl PlainText for UserProfile {
    fn to_plain_text(&self) -> String {
        let name = [self.first_name.as_str(), self.last_name.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let mut lines = vec![format!("ID: {}", self.id), format!("Name: {name}")];
        if !self.usernames.is_empty() {
            let usernames: Vec<String> = self.usernames.iter().map(|u| format!("@{u}")).collect();
            lines.push(format!("Usernames: {}", usernames.join(", ")));
        }
        if let Some(phone) = &self.phone_number {
            lines.push(format!("Phone: {phone}"));
        }
        lines.join("\n")
    }
}

/// TDLib `user` objects for tests, built the way TDLib sends them.
#[cfg(test)]
pub(crate) mod fixtures {
    use serde_json::json;

    /// A regular user, as `getUser` and `updateUser` carry one: `usernames`
    /// `None` is TDLib's null, a user with no username at all.
    pub(crate) fn tdlib_user(
        id: i64,
        first_name: &str,
        last_name: &str,
        usernames: Option<&[&str]>,
        phone_number: &str,
    ) -> tdlib_rs::types::User {
        let usernames = usernames.map(|active| {
            json!({
                "@type": "usernames",
                "active_usernames": active,
                "disabled_usernames": [],
                "editable_username": active.first().copied().unwrap_or(""),
                "collectible_usernames": [],
            })
        });
        serde_json::from_value(json!({
            "@type": "user",
            "id": id,
            "first_name": first_name,
            "last_name": last_name,
            "usernames": usernames,
            "phone_number": phone_number,
            "status": {"@type": "userStatusRecently", "by_my_privacy_settings": false},
            "accent_color_id": 0,
            "background_custom_emoji_id": "0",
            "profile_accent_color_id": -1,
            "profile_background_custom_emoji_id": "0",
            "is_contact": false,
            "is_mutual_contact": false,
            "is_close_friend": false,
            "is_premium": false,
            "is_support": false,
            "restricts_new_chats": false,
            "paid_message_star_count": 0,
            "have_access": true,
            "type": {"@type": "userTypeRegular"},
            "language_code": "",
            "added_to_attachment_menu": false,
        }))
        .expect("fixture is a valid TDLib user")
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::tdlib_user;
    use super::*;
    use serde_json::json;

    /// A fictional user.
    const OLGA: i64 = 555_000_111;

    #[test]
    fn a_user_with_everything_shared() {
        let user = tdlib_user(
            OLGA,
            "Olga",
            "Marsh",
            Some(&["olga_marsh", "olga_m"]),
            "15555550147",
        );
        let profile = UserProfile::from_user(&user);
        assert_eq!(
            serde_json::to_value(&profile).unwrap(),
            json!({
                "id": OLGA,
                "first_name": "Olga",
                "last_name": "Marsh",
                "usernames": ["olga_marsh", "olga_m"],
                "phone_number": "15555550147",
            })
        );
    }

    #[test]
    fn a_phone_telegram_does_not_share_is_absent_never_empty() {
        let profile = UserProfile::from_user(&tdlib_user(
            OLGA,
            "Olga",
            "Marsh",
            Some(&["olga_marsh"]),
            "",
        ));
        assert_eq!(profile.phone_number, None);
        let wire = serde_json::to_value(&profile).unwrap();
        assert!(wire.get("phone_number").is_none(), "{wire}");
    }

    #[test]
    fn no_username_is_an_empty_list_on_the_wire() {
        // TDLib's null and an empty list alike: a consumer reads `[]` and
        // drops the username it held.
        for usernames in [None, Some(&[][..])] {
            let profile = UserProfile::from_user(&tdlib_user(OLGA, "Olga", "", usernames, ""));
            let wire = serde_json::to_value(&profile).unwrap();
            assert_eq!(wire["usernames"], json!([]), "{usernames:?}");
            assert_eq!(wire["last_name"], json!(""), "{usernames:?}");
        }
    }

    #[test]
    fn the_wire_shape_reads_back() {
        let profile = UserProfile::from_user(&tdlib_user(
            OLGA,
            "Olga",
            "Marsh",
            Some(&["olga_marsh"]),
            "15555550147",
        ));
        let line = serde_json::to_string(&profile).unwrap();
        assert_eq!(serde_json::from_str::<UserProfile>(&line).unwrap(), profile);
    }

    #[test]
    fn plain_text_names_what_is_there() {
        let full = UserProfile::from_user(&tdlib_user(
            OLGA,
            "Olga",
            "Marsh",
            Some(&["olga_marsh", "olga_m"]),
            "15555550147",
        ));
        assert_eq!(
            full.to_plain_text(),
            "ID: 555000111\nName: Olga Marsh\nUsernames: @olga_marsh, @olga_m\nPhone: 15555550147"
        );
        let bare = UserProfile::from_user(&tdlib_user(OLGA, "Olga", "", None, ""));
        assert_eq!(bare.to_plain_text(), "ID: 555000111\nName: Olga");
    }
}
