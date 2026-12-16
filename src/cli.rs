use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "tg")]
#[command(version, about = "A modern CLI tool for interacting with Telegram")]
pub struct Cli {
    /// Output in JSON format
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    #[command(
        about = "Authenticate with Telegram",
        long_about = "Authenticate with Telegram and create/update your local session.\n\nRun `tg auth` to start an interactive login flow. You will be prompted for:\n  1. API ID and API hash (from my.telegram.org) — unless already stored or set via TG_API_ID/TG_API_HASH\n  2. Phone number — unless set via TG_PHONE\n  3. Verification code sent to your Telegram app\n  4. 2FA password (if enabled on your account)\n\nOutcome: on success, tg stores your authenticated session and API credentials in the OS data directory (<data_dir>/tg), typically ~/Library/Application Support/tg on macOS and ~/.local/share/tg on Linux, so later commands do not require environment variables.",
        after_help = "Examples:\n  tg auth\n  TG_API_ID=12345 TG_API_HASH=abcdef TG_PHONE=+1234567890 tg auth\n\nEnvironment (optional, will prompt if not set):\n  TG_API_ID    Telegram API ID from my.telegram.org\n  TG_API_HASH  Telegram API hash from my.telegram.org\n  TG_PHONE     Phone number in E.164 format (e.g. +1234567890)"
    )]
    Auth(AuthArgs),

    /// Send a message to a contact or group
    Send(SendArgs),

    /// List 1:1 chats (direct messages only)
    Chats(ChatsArgs),

    /// List group chats only
    Groups(GroupsArgs),

    /// List all unread chats (1:1 and groups)
    Unread(UnreadArgs),

    /// Read messages from a chat
    Messages(MessagesArgs),

    /// Read one message by its id, reactions included, wherever it lies in the chat
    Message(MessageArgs),

    /// React to a message with an emoji, or take a reaction back
    React(ReactArgs),

    /// Download media from a single message
    Download(DownloadArgs),

    /// Mark a chat as read
    MarkRead(MarkReadArgs),

    /// Mark a chat as unread
    MarkUnread(MarkUnreadArgs),

    /// Delete a one-to-one chat for yourself, unless it holds a message later than --through
    DeleteChat(DeleteChatArgs),

    /// Report a chat as spam from its "Report spam" bar
    ReportChat(ReportChatArgs),

    /// Block a sender (a user, or a supergroup or channel), or with --unblock take the block back
    Block(BlockArgs),

    /// Leave a basic group or supergroup
    LeaveChat(LeaveChatArgs),

    /// Search contacts by name
    Search(SearchArgs),

    /// Bulk-sync messages for multiple chats (reads chat_id:HWM map from stdin JSON)
    Sync(SyncArgs),

    /// Show your Telegram user info (ID, name, username, phone)
    Whoami,

    /// Look up one Telegram user by id: name, usernames and, where Telegram shares it, phone number
    User(UserArgs),

    /// Run a long-lived TDLib server on a Unix socket so other `tg` commands skip cold start
    Serve,

    #[command(
        about = "Print message events from a running `tg serve` as NDJSON, one line each",
        long_about = "Subscribe to the running `tg serve` and print every event frame it sends to stdout, one JSON object per line, flushed:\n\n  new_message        {\"chat_id\": i64, \"message_id\": i64}\n  message_edited     {\"chat_id\": i64, \"message_id\": i64}\n  messages_deleted   {\"chat_id\": i64, \"message_ids\": [i64]}\n  chat_last_message  {\"chat_id\": i64, \"message_id\": i64 | null}\n  message_reactions  {\"chat_id\": i64, \"message_id\": i64}\n  user_profile       {\"id\": i64, \"first_name\": str, \"last_name\": str, \"usernames\": [str], \"phone_number\"?: str}\n  lagged             {\"skipped\": u64}\n  heartbeat          {}   (every 30s)\n\nEach line is {\"event\": <name>, \"data\": {...}}. A message's event names a chat and a message and carries no content: fetch the message with `tg sync`, or with `tg message` when it lies below your cursor, as the message of a `message_reactions` event usually does. `user_profile` carries a user's profile itself, on every TDLib `updateUser`, in the shape `tg user <id> --json` prints; `phone_number` is absent where Telegram does not share it. After `lagged`, events were lost; re-sync, and read the users you hold again with `tg user`.\n\n`tg stream` never starts its own TDLib client: without a reachable `tg serve` it exits non-zero at once. It also exits non-zero when `tg serve` closes the stream. It exits 0 when its consumer goes away: once stdout is closed (noticed at the next line, at the latest the heartbeat), or once stdin reaches EOF. Keep stdin open for as long as you want events: under `podman exec -i`, stdin's EOF is the only sign that the caller has gone."
    )]
    Stream,
}

#[derive(Parser, Debug)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub subcommand: Option<AuthSubcommand>,
}

#[derive(Subcommand, Debug)]
pub enum AuthSubcommand {
    /// Authenticate a bot with its token
    Bot(AuthBotArgs),

    /// Show current authentication status and configured bots
    Status,
}

#[derive(Parser, Debug)]
pub struct AuthBotArgs {
    /// Bot token from @BotFather (or set TG_BOT_TOKEN env var)
    #[arg(long, env = "TG_BOT_TOKEN")]
    pub token: Option<String>,
}

#[derive(Parser, Debug)]
pub struct SendArgs {
    /// Contact name (required unless --id, --to, or --group is provided)
    #[arg(required_unless_present_any = ["id", "group", "to"])]
    pub name: Option<String>,

    /// Message text (if omitted, read from stdin)
    #[arg(short, long)]
    pub message: Option<String>,

    /// Chat ID (for piping from search)
    #[arg(long, allow_hyphen_values = true)]
    pub id: Option<i64>,

    /// Recipient by @username or numeric ID
    #[arg(long, allow_hyphen_values = true)]
    pub to: Option<String>,

    /// Send as a bot (@username or numeric ID, must be authenticated via `tg auth bot`)
    #[arg(long = "as")]
    pub send_as: Option<String>,

    /// Group name to send to
    #[arg(long)]
    pub group: Option<String>,

    /// Format the message body: `HTML` or `MarkdownV2` (default: plain text)
    #[arg(long)]
    pub parse_mode: Option<String>,
}

#[derive(Parser, Debug)]
pub struct ChatsArgs {
    /// Maximum number of chats to list
    #[arg(long, default_value = "50")]
    pub limit: i32,

    /// List every private chat, Main and Archive, with no limit (`archived` on each row in --json)
    #[arg(long, conflicts_with = "limit")]
    pub all: bool,
}

#[derive(Parser, Debug)]
pub struct GroupsArgs {
    /// Maximum number of groups to list
    #[arg(long, default_value = "50")]
    pub limit: i32,

    /// List every group and channel, Main and Archive, with no limit (`archived` on each row in --json)
    #[arg(long, conflicts_with = "limit")]
    pub all: bool,
}

#[derive(Parser, Debug)]
pub struct UnreadArgs {
    /// Maximum number of chats to list
    #[arg(long, default_value = "50")]
    pub limit: i32,
}

#[derive(Parser, Debug)]
pub struct MessagesArgs {
    /// Contact or group name
    #[arg(required_unless_present = "chat")]
    pub name: Option<String>,

    /// Chat ID
    #[arg(long, allow_hyphen_values = true)]
    pub chat: Option<i64>,

    /// Maximum number of messages to read
    #[arg(long, default_value = "20")]
    pub limit: i32,

    /// Only include messages since this UTC date (YYYY-MM-DD or ISO 8601, e.g. 2026-03-18T09:34:05Z)
    #[arg(long)]
    pub since_utc: Option<String>,

    /// Return messages in chronological order (oldest first), fetching full history
    #[arg(long)]
    pub oldest_first: bool,
}

#[derive(Parser, Debug)]
pub struct UserArgs {
    /// The user's id, as a message's `sender_id` or a one-to-one chat's id gives it
    #[arg(value_name = "ID")]
    pub user_id: i64,
}

#[derive(Parser, Debug)]
pub struct MessageArgs {
    /// Chat ID (required). Supports negative IDs for supergroups/channels.
    #[arg(long, allow_hyphen_values = true)]
    pub chat: i64,

    /// Message ID, as `tg messages --json` prints it
    #[arg(long, allow_hyphen_values = true)]
    pub message: i64,
}

#[derive(Parser, Debug)]
pub struct ReactArgs {
    /// The emoji to react with, or with --remove the one to take back
    /// (omit it there to take back whatever reaction you have on the message)
    #[arg(required_unless_present = "remove")]
    pub emoji: Option<String>,

    /// Chat ID (required). Supports negative IDs for supergroups/channels.
    #[arg(long, allow_hyphen_values = true)]
    pub chat: i64,

    /// Message ID, as `tg messages --json` prints it
    #[arg(long, allow_hyphen_values = true)]
    pub message: i64,

    /// Take the reaction back instead of adding it
    #[arg(long)]
    pub remove: bool,
}

#[derive(Parser, Debug)]
pub struct DownloadArgs {
    /// Chat ID (required). Supports negative IDs for supergroups/channels.
    #[arg(long, allow_hyphen_values = true)]
    pub chat: i64,

    /// Message ID to download media from
    #[arg(long, allow_hyphen_values = true)]
    pub message: i64,

    /// Directory to save downloaded files to
    #[arg(long, default_value = ".")]
    pub output_dir: PathBuf,

    /// Download priority (1-32). Higher values are downloaded sooner when multiple downloads are queued.
    #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(i32).range(1..=32))]
    pub priority: i32,
}

#[derive(Parser, Debug)]
pub struct MarkReadArgs {
    /// Contact or group name
    #[arg(required_unless_present = "id")]
    pub name: Option<String>,

    /// Chat ID
    #[arg(long, allow_hyphen_values = true)]
    pub id: Option<i64>,
}

#[derive(Parser, Debug)]
pub struct MarkUnreadArgs {
    /// Contact or group name
    #[arg(required_unless_present = "id")]
    pub name: Option<String>,

    /// Chat ID
    #[arg(long, allow_hyphen_values = true)]
    pub id: Option<i64>,
}

#[derive(Parser, Debug)]
pub struct DeleteChatArgs {
    /// Chat ID of the one-to-one chat: the other person's user id
    #[arg(long, allow_hyphen_values = true)]
    pub id: i64,

    /// The date of the newest message you saw there, in Unix seconds: a chat
    /// whose last message is later is not deleted
    #[arg(long, allow_hyphen_values = true)]
    pub through: i64,
}

#[derive(Parser, Debug)]
pub struct ReportChatArgs {
    /// Chat ID: a one-to-one chat's is the other person's user id. Supports
    /// negative IDs for groups.
    #[arg(long, allow_hyphen_values = true)]
    pub chat: i64,

    /// Why the chat is reported
    #[arg(long, value_enum, default_value_t = crate::commands::report_chat::ReportReason::Spam)]
    pub reason: crate::commands::report_chat::ReportReason,
}

#[derive(Parser, Debug)]
pub struct BlockArgs {
    /// The sender's ID: a user's (positive), or a supergroup's or channel's
    /// (negative)
    #[arg(long, allow_hyphen_values = true)]
    pub sender: i64,

    /// Take the block back instead
    #[arg(long)]
    pub unblock: bool,
}

#[derive(Parser, Debug)]
pub struct LeaveChatArgs {
    /// Chat ID of the basic group or supergroup (negative)
    #[arg(long, allow_hyphen_values = true)]
    pub chat: i64,
}

#[derive(Parser, Debug)]
pub struct SearchArgs {
    /// Name to search for
    pub query: String,
}

#[derive(Parser, Debug)]
pub struct SyncArgs {
    /// Override all HWMs with now minus N days (for reconciliation sweeps)
    #[arg(long)]
    pub reconcile_days: Option<u32>,

    /// Maximum messages per chat
    #[arg(long, default_value = "1000")]
    pub limit: i32,

    /// Return the OLDEST `--limit` messages above each HWM, oldest first,
    /// instead of the newest ones; HWM 0 starts at the chat's first message.
    /// Page a gap by re-running with the last id returned as the new HWM.
    #[arg(long, conflicts_with = "reconcile_days")]
    pub oldest_first: bool,

    /// Report a private chat the account has deleted — in no chat list, with no
    /// history left — as `{"chat_deleted": true}` instead of `[]`.
    #[arg(long)]
    pub report_deleted: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn verify_cli() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parse_auth() {
        let cli = Cli::parse_from(["tg", "auth"]);
        assert!(matches!(cli.command, Command::Auth(_)));
    }

    #[test]
    fn auth_help_documents_flow_and_env() {
        let mut cmd = Cli::command();
        let mut help_buf = Vec::new();

        cmd.find_subcommand_mut("auth")
            .expect("auth subcommand should exist")
            .write_long_help(&mut help_buf)
            .expect("writing help should succeed");

        let help = String::from_utf8(help_buf).expect("help should be valid utf-8");

        assert!(help.contains("Verification code"));
        assert!(help.contains("TG_API_ID"));
        assert!(help.contains("TG_API_HASH"));
        assert!(help.contains("Examples:"));
        assert!(help.contains("Outcome:"));
        assert!(help.contains("OS data directory"));
        assert!(help.contains("do not require environment variables"));
        assert!(!help.contains("[env:"));
    }

    #[test]
    fn parse_send_by_name() {
        let cli = Cli::parse_from(["tg", "send", "John Doe", "-m", "Hello!"]);
        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.name, Some("John Doe".to_string()));
                assert_eq!(args.id, None);
                assert_eq!(args.group, None);
                assert_eq!(args.message.as_deref(), Some("Hello!"));
            }
            _ => panic!("Expected Send command"),
        }
    }

    #[test]
    fn parse_send_with_parse_mode() {
        let cli = Cli::parse_from([
            "tg",
            "send",
            "--to",
            "@x",
            "--parse-mode",
            "HTML",
            "-m",
            "hi",
        ]);
        match cli.command {
            Command::Send(args) => assert_eq!(args.parse_mode.as_deref(), Some("HTML")),
            _ => panic!("Expected Send command"),
        }
    }

    #[test]
    fn parse_send_without_parse_mode_is_none() {
        let cli = Cli::parse_from(["tg", "send", "John Doe", "-m", "Hello!"]);
        match cli.command {
            Command::Send(args) => assert_eq!(args.parse_mode, None),
            _ => panic!("Expected Send command"),
        }
    }

    #[test]
    fn parse_send_as_bot_with_parse_mode() {
        // No clap conflict: the bot HTTP path honours the mode too.
        let cli = Cli::parse_from([
            "tg",
            "send",
            "--as",
            "@mybot",
            "--to",
            "@someone",
            "--parse-mode",
            "HTML",
            "-m",
            "hi",
        ]);
        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.send_as.as_deref(), Some("@mybot"));
                assert_eq!(args.parse_mode.as_deref(), Some("HTML"));
            }
            _ => panic!("Expected Send command"),
        }
    }

    #[test]
    fn parse_send_by_id() {
        let cli = Cli::parse_from(["tg", "send", "--id", "123456789", "-m", "Hello!"]);
        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.name, None);
                assert_eq!(args.id, Some(123456789));
                assert_eq!(args.message.as_deref(), Some("Hello!"));
            }
            _ => panic!("Expected Send command"),
        }
    }

    #[test]
    fn parse_send_to_group() {
        let cli = Cli::parse_from([
            "tg",
            "send",
            "--group",
            "Family Chat",
            "-m",
            "Hello everyone!",
        ]);
        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.name, None);
                assert_eq!(args.group, Some("Family Chat".to_string()));
                assert_eq!(args.message.as_deref(), Some("Hello everyone!"));
            }
            _ => panic!("Expected Send command"),
        }
    }

    #[test]
    fn parse_chats_default_limit() {
        let cli = Cli::parse_from(["tg", "chats"]);
        match cli.command {
            Command::Chats(args) => {
                assert_eq!(args.limit, 50);
                assert!(!args.all);
            }
            _ => panic!("Expected Chats command"),
        }
    }

    #[test]
    fn parse_chats_all() {
        let cli = Cli::parse_from(["tg", "chats", "--all"]);
        match cli.command {
            Command::Chats(args) => assert!(args.all),
            _ => panic!("Expected Chats command"),
        }
    }

    #[test]
    fn parse_chats_all_refuses_a_limit() {
        let err = Cli::try_parse_from(["tg", "chats", "--all", "--limit", "5"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn parse_chats_custom_limit() {
        let cli = Cli::parse_from(["tg", "chats", "--limit", "100"]);
        match cli.command {
            Command::Chats(args) => {
                assert_eq!(args.limit, 100);
            }
            _ => panic!("Expected Chats command"),
        }
    }

    #[test]
    fn parse_groups() {
        let cli = Cli::parse_from(["tg", "groups", "--limit", "25"]);
        match cli.command {
            Command::Groups(args) => {
                assert_eq!(args.limit, 25);
                assert!(!args.all);
            }
            _ => panic!("Expected Groups command"),
        }
    }

    #[test]
    fn parse_groups_all() {
        let cli = Cli::parse_from(["tg", "groups", "--all"]);
        match cli.command {
            Command::Groups(args) => assert!(args.all),
            _ => panic!("Expected Groups command"),
        }
        let err = Cli::try_parse_from(["tg", "groups", "--limit", "5", "--all"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn parse_unread() {
        let cli = Cli::parse_from(["tg", "unread"]);
        match cli.command {
            Command::Unread(args) => {
                assert_eq!(args.limit, 50);
            }
            _ => panic!("Expected Unread command"),
        }
    }

    #[test]
    fn parse_message_by_chat_and_id() {
        // A supergroup's id is negative, so both values must take a hyphen.
        let cli = Cli::parse_from([
            "tg",
            "message",
            "--chat",
            "-1001666847309",
            "--message",
            "89508544512",
        ]);
        match cli.command {
            Command::Message(args) => {
                assert_eq!(args.chat, -1001666847309);
                assert_eq!(args.message, 89508544512);
            }
            _ => panic!("Expected Message command"),
        }
    }

    #[test]
    fn message_requires_both_ids() {
        assert!(Cli::try_parse_from(["tg", "message", "--chat", "1"]).is_err());
        assert!(Cli::try_parse_from(["tg", "message", "--message", "1048576"]).is_err());
    }

    #[test]
    fn parse_react_and_take_back() {
        let cli = Cli::parse_from([
            "tg",
            "react",
            "--chat",
            "-1001666847309",
            "--message",
            "89508544512",
            "👍",
        ]);
        match cli.command {
            Command::React(args) => {
                assert_eq!(args.chat, -1001666847309);
                assert_eq!(args.message, 89508544512);
                assert_eq!(args.emoji.as_deref(), Some("👍"));
                assert!(!args.remove);
            }
            _ => panic!("Expected React command"),
        }

        // Taking back needs no emoji: it takes back whatever the account has.
        let cli = Cli::parse_from([
            "tg",
            "react",
            "--chat",
            "123",
            "--message",
            "89508544512",
            "--remove",
        ]);
        match cli.command {
            Command::React(args) => {
                assert_eq!(args.emoji, None);
                assert!(args.remove);
            }
            _ => panic!("Expected React command"),
        }
    }

    #[test]
    fn react_needs_an_emoji_unless_it_takes_back() {
        assert!(
            Cli::try_parse_from(["tg", "react", "--chat", "123", "--message", "1048576"]).is_err()
        );
    }

    #[test]
    fn stream_help_names_every_event() {
        let mut cmd = Cli::command();
        let mut help = Vec::new();
        cmd.find_subcommand_mut("stream")
            .expect("stream subcommand should exist")
            .write_long_help(&mut help)
            .expect("writing help should succeed");
        let help = String::from_utf8(help).unwrap();
        for event in [
            "new_message",
            "message_edited",
            "messages_deleted",
            "chat_last_message",
            "message_reactions",
            "user_profile",
            "lagged",
            "heartbeat",
        ] {
            assert!(help.contains(event), "stream help should name {event}");
        }
    }

    #[test]
    fn parse_messages_by_name() {
        let cli = Cli::parse_from(["tg", "messages", "John Doe"]);
        match cli.command {
            Command::Messages(args) => {
                assert_eq!(args.name, Some("John Doe".to_string()));
                assert_eq!(args.chat, None);
                assert_eq!(args.limit, 20);
            }
            _ => panic!("Expected Messages command"),
        }
    }

    #[test]
    fn parse_messages_by_id() {
        let cli = Cli::parse_from(["tg", "messages", "--chat", "123456789", "--limit", "50"]);
        match cli.command {
            Command::Messages(args) => {
                assert_eq!(args.name, None);
                assert_eq!(args.chat, Some(123456789));
                assert_eq!(args.limit, 50);
            }
            _ => panic!("Expected Messages command"),
        }
    }

    #[test]
    fn parse_download_defaults() {
        let cli = Cli::parse_from(["tg", "download", "--chat", "123456789", "--message", "42"]);
        match cli.command {
            Command::Download(args) => {
                assert_eq!(args.chat, 123456789);
                assert_eq!(args.message, 42);
                assert_eq!(args.output_dir, PathBuf::from("."));
                assert_eq!(args.priority, 16);
            }
            _ => panic!("Expected Download command"),
        }
    }

    #[test]
    fn parse_download_negative_chat_id() {
        let cli = Cli::parse_from([
            "tg",
            "download",
            "--chat",
            "-1001666847309",
            "--message",
            "42",
        ]);
        match cli.command {
            Command::Download(args) => {
                assert_eq!(args.chat, -1001666847309);
                assert_eq!(args.message, 42);
            }
            _ => panic!("Expected Download command"),
        }
    }

    #[test]
    fn parse_download_custom_args() {
        let cli = Cli::parse_from([
            "tg",
            "download",
            "--chat",
            "123456789",
            "--message",
            "42",
            "--output-dir",
            "/tmp/tg-downloads",
            "--priority",
            "32",
        ]);
        match cli.command {
            Command::Download(args) => {
                assert_eq!(args.chat, 123456789);
                assert_eq!(args.message, 42);
                assert_eq!(args.output_dir, PathBuf::from("/tmp/tg-downloads"));
                assert_eq!(args.priority, 32);
            }
            _ => panic!("Expected Download command"),
        }
    }

    #[test]
    fn parse_download_rejects_low_priority() {
        let cli = Cli::try_parse_from([
            "tg",
            "download",
            "--chat",
            "123456789",
            "--message",
            "42",
            "--priority",
            "0",
        ]);
        assert!(cli.is_err());
    }

    #[test]
    fn parse_download_rejects_high_priority() {
        let cli = Cli::try_parse_from([
            "tg",
            "download",
            "--chat",
            "123456789",
            "--message",
            "42",
            "--priority",
            "33",
        ]);
        assert!(cli.is_err());
    }

    #[test]
    fn parse_download_rejects_repeated_message_flag() {
        let cli = Cli::try_parse_from([
            "tg",
            "download",
            "--chat",
            "123456789",
            "--message",
            "42",
            "--message",
            "43",
        ]);
        assert!(cli.is_err());
    }

    #[test]
    fn parse_mark_read() {
        let cli = Cli::parse_from(["tg", "mark-read", "John Doe"]);
        match cli.command {
            Command::MarkRead(args) => {
                assert_eq!(args.name, Some("John Doe".to_string()));
                assert_eq!(args.id, None);
            }
            _ => panic!("Expected MarkRead command"),
        }
    }

    #[test]
    fn parse_mark_unread() {
        let cli = Cli::parse_from(["tg", "mark-unread", "--id", "123456789"]);
        match cli.command {
            Command::MarkUnread(args) => {
                assert_eq!(args.name, None);
                assert_eq!(args.id, Some(123456789));
            }
            _ => panic!("Expected MarkUnread command"),
        }
    }

    #[test]
    fn parse_search() {
        let cli = Cli::parse_from(["tg", "search", "John"]);
        match cli.command {
            Command::Search(args) => {
                assert_eq!(args.query, "John");
            }
            _ => panic!("Expected Search command"),
        }
    }

    #[test]
    fn parse_json_flag() {
        let cli = Cli::parse_from(["tg", "--json", "chats"]);
        assert!(cli.json);
    }

    #[test]
    fn parse_json_flag_after_command() {
        let cli = Cli::parse_from(["tg", "chats", "--json"]);
        assert!(cli.json);
    }

    // Negative ID tests (supergroups have negative IDs like -1001234567890)

    #[test]
    fn parse_messages_by_negative_id() {
        let cli = Cli::parse_from(["tg", "messages", "--chat", "-1001666847309"]);
        match cli.command {
            Command::Messages(args) => {
                assert_eq!(args.chat, Some(-1001666847309));
                assert_eq!(args.name, None);
            }
            _ => panic!("Expected Messages command"),
        }
    }

    #[test]
    fn parse_messages_with_since_utc() {
        let cli = Cli::parse_from([
            "tg",
            "messages",
            "--chat",
            "123456789",
            "--since-utc",
            "2026-03-01",
        ]);
        match cli.command {
            Command::Messages(args) => {
                assert_eq!(args.since_utc, Some("2026-03-01".to_string()));
                assert_eq!(args.limit, 20);
            }
            _ => panic!("Expected Messages command"),
        }
    }

    #[test]
    fn parse_messages_with_since_utc_and_limit() {
        let cli = Cli::parse_from([
            "tg",
            "messages",
            "--chat",
            "123456789",
            "--since-utc",
            "2026-03-01",
            "--limit",
            "5",
        ]);
        match cli.command {
            Command::Messages(args) => {
                assert_eq!(args.since_utc, Some("2026-03-01".to_string()));
                assert_eq!(args.limit, 5);
            }
            _ => panic!("Expected Messages command"),
        }
    }

    #[test]
    fn parse_messages_without_since_utc() {
        let cli = Cli::parse_from(["tg", "messages", "John Doe"]);
        match cli.command {
            Command::Messages(args) => {
                assert_eq!(args.since_utc, None);
            }
            _ => panic!("Expected Messages command"),
        }
    }

    #[test]
    fn parse_messages_oldest_first() {
        let cli = Cli::parse_from(["tg", "messages", "--chat", "123", "--oldest-first"]);
        match cli.command {
            Command::Messages(args) => {
                assert!(args.oldest_first);
            }
            _ => panic!("Expected Messages command"),
        }
    }

    #[test]
    fn parse_messages_oldest_first_with_limit() {
        let cli = Cli::parse_from([
            "tg",
            "messages",
            "--chat",
            "123",
            "--oldest-first",
            "--limit",
            "1000",
        ]);
        match cli.command {
            Command::Messages(args) => {
                assert!(args.oldest_first);
                assert_eq!(args.limit, 1000);
            }
            _ => panic!("Expected Messages command"),
        }
    }

    #[test]
    fn parse_messages_without_oldest_first() {
        let cli = Cli::parse_from(["tg", "messages", "--chat", "123"]);
        match cli.command {
            Command::Messages(args) => {
                assert!(!args.oldest_first);
            }
            _ => panic!("Expected Messages command"),
        }
    }

    #[test]
    fn parse_messages_rejects_legacy_id_flag() {
        let cli = Cli::try_parse_from(["tg", "messages", "--id", "123456789"]);
        assert!(cli.is_err());
    }

    #[test]
    fn parse_send_by_negative_id() {
        let cli = Cli::parse_from(["tg", "send", "--id", "-1001234567890", "-m", "hi"]);
        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.id, Some(-1001234567890));
            }
            _ => panic!("Expected Send command"),
        }
    }

    #[test]
    fn parse_mark_read_by_negative_id() {
        let cli = Cli::parse_from(["tg", "mark-read", "--id", "-1001234567890"]);
        match cli.command {
            Command::MarkRead(args) => {
                assert_eq!(args.id, Some(-1001234567890));
            }
            _ => panic!("Expected MarkRead command"),
        }
    }

    #[test]
    fn parse_delete_chat() {
        let cli = Cli::parse_from([
            "tg",
            "delete-chat",
            "--id",
            "123456789",
            "--through",
            "1790000000",
        ]);
        match cli.command {
            Command::DeleteChat(args) => {
                assert_eq!(args.id, 123456789);
                assert_eq!(args.through, 1790000000);
            }
            _ => panic!("Expected DeleteChat command"),
        }
    }

    #[test]
    fn delete_chat_needs_a_through() {
        // The bound is the whole guard: without it a chat would be deleted
        // whatever came in since.
        assert!(Cli::try_parse_from(["tg", "delete-chat", "--id", "123456789"]).is_err());
    }

    #[test]
    fn parse_report_chat_defaults_to_spam() {
        let cli = Cli::parse_from(["tg", "report-chat", "--chat", "-1009876543210"]);
        match cli.command {
            Command::ReportChat(args) => {
                assert_eq!(args.chat, -1009876543210);
                assert_eq!(
                    args.reason,
                    crate::commands::report_chat::ReportReason::Spam
                );
            }
            _ => panic!("Expected ReportChat command"),
        }
        assert!(
            Cli::try_parse_from(["tg", "report-chat", "--chat", "1", "--reason", "fake"]).is_err()
        );
    }

    #[test]
    fn parse_block_and_unblock() {
        let block = Cli::parse_from(["tg", "block", "--sender", "555000111"]);
        let unblock = Cli::parse_from(["tg", "block", "--sender", "-1009876543210", "--unblock"]);
        match (block.command, unblock.command) {
            (Command::Block(block), Command::Block(unblock)) => {
                assert_eq!((block.sender, block.unblock), (555000111, false));
                assert_eq!((unblock.sender, unblock.unblock), (-1009876543210, true));
            }
            _ => panic!("Expected Block commands"),
        }
    }

    #[test]
    fn parse_leave_chat_by_negative_id() {
        let cli = Cli::parse_from(["tg", "leave-chat", "--chat", "-1009876543210"]);
        match cli.command {
            Command::LeaveChat(args) => assert_eq!(args.chat, -1009876543210),
            _ => panic!("Expected LeaveChat command"),
        }
    }

    #[test]
    fn parse_mark_unread_by_negative_id() {
        let cli = Cli::parse_from(["tg", "mark-unread", "--id", "-1001234567890"]);
        match cli.command {
            Command::MarkUnread(args) => {
                assert_eq!(args.id, Some(-1001234567890));
            }
            _ => panic!("Expected MarkUnread command"),
        }
    }

    #[test]
    fn parse_auth_bot() {
        let cli = Cli::parse_from(["tg", "auth", "bot"]);
        match cli.command {
            Command::Auth(args) => {
                assert!(matches!(args.subcommand, Some(AuthSubcommand::Bot(_))));
            }
            _ => panic!("Expected Auth command"),
        }
    }

    #[test]
    fn parse_auth_bot_with_token() {
        let cli = Cli::parse_from(["tg", "auth", "bot", "--token", "123:ABC"]);
        match cli.command {
            Command::Auth(args) => match args.subcommand {
                Some(AuthSubcommand::Bot(bot_args)) => {
                    assert_eq!(bot_args.token, Some("123:ABC".to_string()));
                }
                _ => panic!("Expected Auth Bot subcommand"),
            },
            _ => panic!("Expected Auth command"),
        }
    }

    #[test]
    fn parse_auth_status() {
        let cli = Cli::parse_from(["tg", "auth", "status"]);
        match cli.command {
            Command::Auth(args) => {
                assert!(matches!(args.subcommand, Some(AuthSubcommand::Status)));
            }
            _ => panic!("Expected Auth command"),
        }
    }

    #[test]
    fn parse_auth_without_subcommand() {
        let cli = Cli::parse_from(["tg", "auth"]);
        match cli.command {
            Command::Auth(args) => {
                assert!(args.subcommand.is_none());
            }
            _ => panic!("Expected Auth command"),
        }
    }

    #[test]
    fn parse_send_with_as_and_to() {
        let cli = Cli::parse_from([
            "tg", "send", "--as", "@mybot", "--to", "@someone", "-m", "hello",
        ]);
        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.send_as, Some("@mybot".to_string()));
                assert_eq!(args.to, Some("@someone".to_string()));
                assert_eq!(args.message.as_deref(), Some("hello"));
                assert_eq!(args.name, None);
            }
            _ => panic!("Expected Send command"),
        }
    }

    #[test]
    fn parse_send_with_to_numeric() {
        let cli = Cli::parse_from(["tg", "send", "--to", "123456", "-m", "hi"]);
        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.to, Some("123456".to_string()));
                assert_eq!(args.send_as, None);
                assert_eq!(args.name, None);
            }
            _ => panic!("Expected Send command"),
        }
    }

    #[test]
    fn parse_send_with_to_name() {
        let cli = Cli::parse_from(["tg", "send", "--to", "John Doe", "-m", "hi"]);
        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.to, Some("John Doe".to_string()));
                assert_eq!(args.name, None);
            }
            _ => panic!("Expected Send command"),
        }
    }

    #[test]
    fn parse_send_with_as_only_requires_to_or_id_or_name() {
        // --as alone without a recipient should fail
        let cli = Cli::try_parse_from(["tg", "send", "--as", "@mybot", "-m", "hi"]);
        assert!(cli.is_err());
    }

    #[test]
    fn parse_serve() {
        let cli = Cli::parse_from(["tg", "serve"]);
        assert!(matches!(cli.command, Command::Serve));
    }

    #[test]
    fn parse_stream() {
        let cli = Cli::parse_from(["tg", "stream"]);
        assert!(matches!(cli.command, Command::Stream));
    }

    #[test]
    fn stream_takes_no_arguments() {
        assert!(Cli::try_parse_from(["tg", "stream", "--limit", "5"]).is_err());
    }

    #[test]
    fn parse_stream_json() {
        // `--json` is global: the frames are JSON either way.
        let cli = Cli::parse_from(["tg", "stream", "--json"]);
        assert!(matches!(cli.command, Command::Stream));
        assert!(cli.json);
    }

    #[test]
    fn parse_user() {
        let cli = Cli::parse_from(["tg", "user", "555000111", "--json"]);
        assert!(cli.json);
        match cli.command {
            Command::User(args) => assert_eq!(args.user_id, 555_000_111),
            other => panic!("Expected User command, got {other:?}"),
        }
    }

    #[test]
    fn user_needs_a_numeric_id() {
        assert!(Cli::try_parse_from(["tg", "user"]).is_err());
        assert!(Cli::try_parse_from(["tg", "user", "@olga_marsh"]).is_err());
    }

    #[test]
    fn parse_sync_defaults() {
        let cli = Cli::parse_from(["tg", "sync"]);
        match cli.command {
            Command::Sync(args) => {
                assert_eq!(args.limit, 1000);
                assert!(args.reconcile_days.is_none());
            }
            _ => panic!("Expected Sync command"),
        }
    }

    #[test]
    fn parse_sync_with_reconcile_days() {
        let cli = Cli::parse_from(["tg", "sync", "--reconcile-days", "7"]);
        match cli.command {
            Command::Sync(args) => {
                assert_eq!(args.reconcile_days, Some(7));
            }
            _ => panic!("Expected Sync command"),
        }
    }

    #[test]
    fn parse_sync_oldest_first() {
        let cli = Cli::parse_from(["tg", "sync", "--oldest-first", "--limit", "100"]);
        match cli.command {
            Command::Sync(args) => {
                assert!(args.oldest_first);
                assert_eq!(args.limit, 100);
            }
            _ => panic!("Expected Sync command"),
        }
    }

    #[test]
    fn parse_sync_defaults_to_newest_first() {
        let cli = Cli::parse_from(["tg", "sync"]);
        match cli.command {
            Command::Sync(args) => assert!(!args.oldest_first),
            _ => panic!("Expected Sync command"),
        }
    }

    #[test]
    fn parse_sync_oldest_first_conflicts_with_reconcile_days() {
        let err = Cli::try_parse_from(["tg", "sync", "--oldest-first", "--reconcile-days", "7"])
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn parse_sync_report_deleted_goes_with_every_mode() {
        for extra in [
            &[][..],
            &["--oldest-first"][..],
            &["--reconcile-days", "7"][..],
        ] {
            let mut argv = vec!["tg", "sync", "--report-deleted"];
            argv.extend_from_slice(extra);
            match Cli::parse_from(argv).command {
                Command::Sync(args) => assert!(args.report_deleted, "{extra:?}"),
                _ => panic!("Expected Sync command"),
            }
        }
    }

    #[test]
    fn parse_sync_does_not_report_deleted_by_default() {
        match Cli::parse_from(["tg", "sync"]).command {
            Command::Sync(args) => assert!(!args.report_deleted),
            _ => panic!("Expected Sync command"),
        }
    }

    #[test]
    fn parse_sync_with_limit() {
        let cli = Cli::parse_from(["tg", "sync", "--limit", "500"]);
        match cli.command {
            Command::Sync(args) => {
                assert_eq!(args.limit, 500);
            }
            _ => panic!("Expected Sync command"),
        }
    }
}
