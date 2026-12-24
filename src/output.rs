use colored::Colorize;
use comfy_table::{Attribute, Cell, CellAlignment, ContentArrangement, Table};
use serde::{Deserialize, Serialize};
use std::env;
use terminal_size::terminal_size;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Plain,
    Json,
}

impl OutputFormat {
    pub fn from_json_flag(json: bool) -> Self {
        if json {
            OutputFormat::Json
        } else {
            OutputFormat::Plain
        }
    }
}

pub fn print_output<T: Serialize + PlainText>(format: OutputFormat, data: &T) {
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(data).unwrap());
        }
        OutputFormat::Plain => {
            println!("{}", data.to_plain_text());
        }
    }
}

pub fn print_list<T: Serialize + PlainText>(format: OutputFormat, items: &[T]) {
    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(items).unwrap());
        }
        OutputFormat::Plain => {
            for item in items {
                println!("{}", item.to_plain_text());
            }
        }
    }
}

pub fn print_success(message: &str) {
    println!("{} {}", "✓".green(), message);
}

pub fn print_error(message: &str) {
    eprintln!("{} {}", "✗".red(), message);
}

pub trait PlainText {
    fn to_plain_text(&self) -> String;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatInfo {
    pub id: i64,
    pub name: String,
    /// Telegram's `userTypeBot` marker for the chat's counterpart. `None` when
    /// the chat has no single user counterpart (group, channel) or the user
    /// could not be read — never `false` on a guess.
    #[serde(default)]
    pub is_bot: Option<bool>,
    /// A channel: TDLib's `chatTypeSupergroup` with `is_channel`. Read off the
    /// chat's type, so it is always known; a row from a `tg serve` older than
    /// 0.13.0 has no key and reads `false`.
    #[serde(default)]
    pub is_channel: bool,
    pub unread_count: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
    /// Which list the chat is in: `true` for Archive, `false` for Main. Only
    /// a listing of every chat (`chats`/`groups` with `all`) says; every
    /// other row leaves the key out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
}

impl PlainText for ChatInfo {
    fn to_plain_text(&self) -> String {
        let unread = if self.unread_count > 0 {
            format!(" ({})", self.unread_count.to_string().yellow())
        } else {
            String::new()
        };
        format!("{}  {}{}", self.id, self.name.bold(), unread)
    }
}

fn terminal_width() -> usize {
    if let Some((terminal_size::Width(width), _)) = terminal_size() {
        return width as usize;
    }

    env::var("COLUMNS")
        .ok()
        .and_then(|cols| cols.parse::<usize>().ok())
        .filter(|cols| *cols > 0)
        .unwrap_or(80)
}

fn display_width(text: &str) -> usize {
    text.width()
}

fn strip_ansi(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for next in chars.by_ref() {
                if next == 'm' {
                    break;
                }
            }
            continue;
        }
        result.push(ch);
    }
    result
}

fn max_visible_width(text: &str) -> usize {
    text.lines()
        .map(|line| display_width(&strip_ansi(line)))
        .max()
        .unwrap_or(0)
}

fn single_line(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn truncate_with_ellipsis(text: &str, max_width: usize) -> String {
    use unicode_width::UnicodeWidthChar;

    if max_width == 0 {
        return String::new();
    }

    let text_width = display_width(text);
    if text_width <= max_width {
        return text.to_string();
    }

    if max_width < 3 {
        return ".".repeat(max_width);
    }

    let target_width = max_width - 3;
    let mut result = String::new();
    let mut current_width = 0;

    for ch in text.chars() {
        let ch_width = ch.width().unwrap_or(0);
        if current_width + ch_width > target_width {
            break;
        }
        result.push(ch);
        current_width += ch_width;
    }

    result.push_str("...");
    result
}

fn chats_table_overhead() -> usize {
    let mut table = Table::new();
    table.load_style(comfy_table::presets::NOTHING);
    table.set_content_arrangement(ContentArrangement::Dynamic);
    table.set_header(vec![
        Cell::new("H"),
        Cell::new("H"),
        Cell::new("H"),
        Cell::new("H"),
    ]);
    table.add_row(vec![
        Cell::new("x"),
        Cell::new("x"),
        Cell::new("x"),
        Cell::new("x"),
    ]);
    let rendered = table.to_string();
    max_visible_width(&rendered).saturating_sub(4)
}

/// Print a list of chats as a formatted table
pub fn print_chats_table(chats: &[ChatInfo]) {
    if chats.is_empty() {
        return;
    }

    let name_width = chats
        .iter()
        .map(|c| display_width(&c.name))
        .max()
        .unwrap_or(4)
        .max(display_width("Name"));
    let id_width = chats
        .iter()
        .map(|c| display_width(&c.id.to_string()))
        .max()
        .unwrap_or(7)
        .max(display_width("Chat ID"));
    let unread_width = chats
        .iter()
        .map(|c| display_width(&c.unread_count.to_string()))
        .max()
        .unwrap_or(6)
        .max(display_width("Unread"));

    let overhead = chats_table_overhead();
    let base_width = name_width + id_width + unread_width + overhead;
    // Add safety margin for emoji width calculation differences
    let available = terminal_width().saturating_sub(base_width + 4);
    let max_last_width = available.max(1);

    let last_header = truncate_with_ellipsis("Last message", max_last_width);

    let mut table = Table::new();
    table.load_style(comfy_table::presets::NOTHING);
    table.set_content_arrangement(ContentArrangement::Disabled);
    table.set_header(vec![
        Cell::new("Name")
            .add_attribute(Attribute::Bold)
            .add_attribute(Attribute::Underlined),
        Cell::new("Chat ID")
            .add_attribute(Attribute::Bold)
            .add_attribute(Attribute::Underlined),
        Cell::new("Unread")
            .add_attribute(Attribute::Bold)
            .add_attribute(Attribute::Underlined),
        Cell::new(last_header)
            .add_attribute(Attribute::Bold)
            .add_attribute(Attribute::Underlined),
    ]);

    for chat in chats {
        let last_message = chat.last_message.as_deref().unwrap_or("-");
        let last_message = single_line(last_message);
        let last_message = truncate_with_ellipsis(&last_message, max_last_width);
        table.add_row(vec![
            Cell::new(&chat.name),
            Cell::new(chat.id),
            Cell::new(chat.unread_count),
            Cell::new(last_message),
        ]);
    }

    // Set right alignment for numeric columns and prevent wrapping
    for (index, column) in table.column_iter_mut().enumerate() {
        // Use a delimiter that won't appear in text to prevent wrapping
        column.set_delimiter('\0');
        if index == 1 || index == 2 {
            column.set_cell_alignment(CellAlignment::Right);
        }
    }

    println!("{table}");
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContactInfo {
    pub id: i64,
    pub name: String,
    /// Telegram's `userTypeBot` marker. `None` only when the value is unknown,
    /// e.g. a payload from a `tg serve` older than 0.4.4.
    #[serde(default)]
    pub is_bot: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
}

impl PlainText for ContactInfo {
    fn to_plain_text(&self) -> String {
        // Single row format: Name | Username | Chat ID | Phone
        let username = self.username.as_deref().unwrap_or("-");
        let phone = self.phone.as_deref().unwrap_or("-");
        format!("{}  @{}  {}  {}", self.name, username, self.id, phone)
    }
}

/// Print a list of contacts as a formatted table
pub fn print_contacts_table(contacts: &[ContactInfo]) {
    if contacts.is_empty() {
        return;
    }

    let mut table = Table::new();
    table.load_style(comfy_table::presets::NOTHING);
    table.set_content_arrangement(ContentArrangement::Disabled);
    table.set_header(vec![
        Cell::new("Name")
            .add_attribute(Attribute::Bold)
            .add_attribute(Attribute::Underlined),
        Cell::new("Username")
            .add_attribute(Attribute::Bold)
            .add_attribute(Attribute::Underlined),
        Cell::new("Chat ID")
            .add_attribute(Attribute::Bold)
            .add_attribute(Attribute::Underlined),
        Cell::new("Phone")
            .add_attribute(Attribute::Bold)
            .add_attribute(Attribute::Underlined),
    ]);

    for contact in contacts {
        let username = contact
            .username
            .as_ref()
            .map(|u| format!("@{}", u))
            .unwrap_or_else(|| "-".to_string());
        let phone = contact.phone.as_deref().unwrap_or("-");
        table.add_row(vec![
            Cell::new(&contact.name),
            Cell::new(username),
            Cell::new(contact.id),
            Cell::new(phone),
        ]);
    }

    // Set right alignment for numeric column and prevent wrapping
    for (index, column) in table.column_iter_mut().enumerate() {
        column.set_delimiter('\0');
        if index == 2 {
            column.set_cell_alignment(CellAlignment::Right);
        }
    }

    println!("{table}");
}

fn messages_table_string(messages: &[MessageInfo]) -> String {
    let mut table = Table::new();
    table.load_style(comfy_table::presets::NOTHING);
    table.set_content_arrangement(ContentArrangement::Disabled);
    table.set_header(vec![
        Cell::new("Message ID")
            .add_attribute(Attribute::Bold)
            .add_attribute(Attribute::Underlined),
        Cell::new("Timestamp")
            .add_attribute(Attribute::Bold)
            .add_attribute(Attribute::Underlined),
        Cell::new("Sender")
            .add_attribute(Attribute::Bold)
            .add_attribute(Attribute::Underlined),
        Cell::new("Message")
            .add_attribute(Attribute::Bold)
            .add_attribute(Attribute::Underlined),
    ]);

    for message in messages {
        let sender = if message.is_outgoing {
            "You".to_string()
        } else {
            if let Some(id) = message.sender_id {
                format!("{} ({})", message.sender, id)
            } else {
                message.sender.clone()
            }
        };
        table.add_row(vec![
            Cell::new(message.id),
            Cell::new(&message.date),
            Cell::new(sender),
            Cell::new(single_line(&message.text)),
        ]);
    }

    // Right align message ID column and prevent wrapping.
    for (index, column) in table.column_iter_mut().enumerate() {
        column.set_delimiter('\0');
        if index == 0 {
            column.set_cell_alignment(CellAlignment::Right);
        }
    }

    table.to_string()
}

/// Print a list of messages as a formatted table
pub fn print_messages_table(messages: &[MessageInfo]) {
    if messages.is_empty() {
        return;
    }
    println!("{}", messages_table_string(messages));
}

/// One answer of a poll.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PollOptionInfo {
    pub text: String,
    /// Telegram counts an option's voters for an account only once it voted
    /// or the poll is closed: until then `0`, while `total_voter_count` counts.
    pub voter_count: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MessageContentDetails {
    Text {
        text: String,
    },
    Photo {
        width: Option<i32>,
        height: Option<i32>,
        caption: Option<String>,
        has_spoiler: bool,
        is_secret: bool,
    },
    Video {
        width: i32,
        height: i32,
        duration_seconds: i32,
        caption: Option<String>,
        file_name: Option<String>,
        mime_type: Option<String>,
        has_spoiler: bool,
        is_secret: bool,
        supports_streaming: bool,
    },
    Document {
        caption: Option<String>,
        file_name: Option<String>,
        mime_type: Option<String>,
    },
    Sticker {
        emoji: Option<String>,
        width: i32,
        height: i32,
        format: String,
    },
    Audio {
        title: Option<String>,
        performer: Option<String>,
        duration_seconds: i32,
        caption: Option<String>,
        file_name: Option<String>,
        mime_type: Option<String>,
    },
    Voice {
        duration_seconds: i32,
        caption: Option<String>,
        mime_type: Option<String>,
        is_listened: bool,
    },
    Animation {
        width: i32,
        height: i32,
        duration_seconds: i32,
        caption: Option<String>,
        file_name: Option<String>,
        mime_type: Option<String>,
        has_spoiler: bool,
        is_secret: bool,
    },
    VideoNote {
        duration_seconds: i32,
        length: i32,
        is_viewed: bool,
        is_secret: bool,
    },
    Location {
        latitude: f64,
        longitude: f64,
        horizontal_accuracy: f64,
        live_period: i32,
        expires_in: i32,
        heading: i32,
        proximity_alert_radius: i32,
    },
    Contact {
        phone_number: String,
        first_name: String,
        last_name: Option<String>,
        user_id: i64,
        vcard: Option<String>,
        /// The active usernames of the user `user_id` names, in TDLib's order,
        /// read when the message is read (not when it was shared); absent when
        /// there are none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        usernames: Vec<String>,
    },
    Emoji {
        emoji: Option<String>,
        sticker_width: i32,
        sticker_height: i32,
        fitzpatrick_type: i32,
        sticker_format: Option<String>,
        custom_emoji_id: Option<i64>,
        has_sound: bool,
    },
    Poll {
        question: String,
        option_count: usize,
        /// Each answer with its voters, in Telegram's order (since 0.25.0).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<PollOptionInfo>,
        total_voter_count: i32,
        is_anonymous: bool,
        is_closed: bool,
        poll_type: String,
    },
    Call {
        is_video: bool,
        discard_reason: String,
        duration_seconds: i32,
    },
    ContactRegistered {},
    Venue {
        title: String,
        address: String,
        latitude: f64,
        longitude: f64,
        provider: Option<String>,
    },
    PinMessage {
        pinned_message_id: i64,
    },
    GiftedPremium {
        gifter_user_id: i64,
        currency: String,
        amount: i64,
        month_count: i32,
    },
    Dice {
        emoji: String,
        value: i32,
    },
    Game {
        title: String,
        short_name: String,
        description: String,
    },
    Story {
        story_poster_chat_id: i64,
        story_id: i32,
        via_mention: bool,
    },
    Invoice {
        title: String,
        currency: String,
        total_amount: i64,
        is_test: bool,
    },
    VideoChatScheduled {
        group_call_id: i32,
        start_date: i32,
    },
    VideoChatStarted {
        group_call_id: i32,
    },
    VideoChatEnded {
        duration_seconds: i32,
    },
    InviteVideoChatParticipants {
        group_call_id: i32,
        user_ids: Vec<i64>,
    },
    BasicGroupChatCreate {
        title: String,
        member_user_ids: Vec<i64>,
    },
    SupergroupChatCreate {
        title: String,
    },
    ChatChangeTitle {
        title: String,
    },
    ChatChangePhoto {},
    ChatDeletePhoto {},
    ChatAddMembers {
        member_user_ids: Vec<i64>,
    },
    ChatJoinByLink {},
    ChatJoinByRequest {},
    ChatDeleteMember {
        user_id: i64,
    },
    ChatUpgradeTo {
        supergroup_id: i64,
    },
    ChatUpgradeFrom {
        title: String,
        basic_group_id: i64,
    },
    ScreenshotTaken {},
    ChatSetBackground {
        old_background_message_id: i64,
        only_for_self: bool,
    },
    ChatSetTheme {
        theme: Option<String>,
    },
    ChatSetMessageAutoDeleteTime {
        message_auto_delete_time: i32,
        from_user_id: i64,
    },
    ChatBoost {
        boost_count: i32,
    },
    ForumTopicCreated {
        name: String,
    },
    ForumTopicEdited {
        name: String,
        edit_icon_custom_emoji_id: bool,
        icon_custom_emoji_id: i64,
    },
    ForumTopicIsClosedToggled {
        is_closed: bool,
    },
    ForumTopicIsHiddenToggled {
        is_hidden: bool,
    },
    SuggestProfilePhoto {},
    CustomServiceAction {
        text: String,
    },
    GameScore {
        game_message_id: i64,
        game_id: i64,
        score: i32,
    },
    PaymentSuccessful {
        invoice_chat_id: i64,
        invoice_message_id: i64,
        currency: String,
        total_amount: i64,
        is_recurring: bool,
        invoice_name: Option<String>,
    },
    PremiumGiftCode {
        is_from_giveaway: bool,
        is_unclaimed: bool,
        currency: String,
        amount: i64,
        month_count: i32,
        code: String,
    },
    Giveaway {
        winner_count: i32,
    },
    GiveawayCompleted {
        giveaway_message_id: i64,
        winner_count: i32,
        unclaimed_prize_count: i32,
    },
    GiveawayCreated {},
    GiveawayWinners {
        boosted_chat_id: i64,
        giveaway_message_id: i64,
        winner_count: i32,
        winner_user_ids: Vec<i64>,
        unclaimed_prize_count: i32,
    },
    UsersShared {
        button_id: i32,
    },
    ChatShared {
        button_id: i32,
    },
    BotWriteAccessAllowed {},
    WebAppDataSent {
        button_text: String,
    },
    PassportDataSent {},
    ProximityAlertTriggered {
        distance: i32,
    },
    ExpiredPhoto {},
    ExpiredVideo {},
    ExpiredVideoNote {},
    ExpiredVoiceNote {},
    GroupCall {
        is_video: bool,
        duration: i32,
    },
    GiftedStars {
        gifter_user_id: i64,
        receiver_user_id: i64,
        star_count: i64,
    },
    PaidMedia {
        star_count: i64,
        caption: Option<String>,
    },
    Gift {},
    GiveawayPrizeStars {
        star_count: i64,
        giveaway_message_id: i64,
    },
    ChatOwnerChanged {
        new_owner_user_id: i64,
    },
    ChatOwnerLeft {
        new_owner_user_id: i64,
    },
    PaymentRefunded {
        currency: String,
        total_amount: i64,
    },
    Unsupported {
        tdlib_type: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageFileRef {
    pub file_id: i32,
    pub is_primary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub size_bytes: i64,
    pub expected_size_bytes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_unique_id: Option<String>,
    pub can_be_downloaded: bool,
    pub is_downloaded: bool,
}

/// Someone other than the account whom Telegram names for a reaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionSender {
    /// The user's id, as `sender_id` gives it on a message. `null` when the
    /// reaction was made as a chat (a channel, or a group's anonymous admin),
    /// as `sender_id` is on a message such a chat sent.
    pub id: Option<i64>,
    /// The user's display name, or the chat's title. Absent when TDLib does
    /// not know it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// One emoji on a message: how many reacted with it, whether the account did,
/// and the other people Telegram names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageReactionInfo {
    /// The emoji as Telegram holds it. Its own reactions carry no variation
    /// selector (its heart is the bare U+2764). A custom emoji is listed
    /// under the standard emoji it stands for, spelled as its sticker spells
    /// it, which may carry one: compare emoji without U+FE0F.
    pub emoji: String,
    /// Everyone who reacted with it, the account included.
    pub count: i32,
    /// The account itself reacted with it.
    pub chosen: bool,
    /// The OTHER people Telegram names: at most three, and none in a large
    /// group. Never the account itself, which `chosen` already says, so
    /// `count - chosen - recent_senders.len()` is the number nobody is named
    /// for.
    pub recent_senders: Vec<ReactionSender>,
}

/// One piece of a message's formatting, over the `text` tg writes beside it:
/// `at` and `len` count UTF-8 bytes of that `text`, `kind` is one of `link`,
/// `bold`, `italic`, `strike` and `code`, and `url` is a link's address alone
/// (docs/architecture/messages.md, *A message's `text`*).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextMark {
    #[serde(rename = "k")]
    pub kind: MarkKind,
    pub at: usize,
    pub len: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarkKind {
    Link,
    Bold,
    Italic,
    Strike,
    Code,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageInfo {
    pub id: i64,
    pub chat_id: i64,
    pub sender_id: Option<i64>,
    pub sender: String,
    /// Telegram's `userTypeBot` marker for the sender. `false` for a human and
    /// for a chat sender (a channel or group posts as a chat, not as a user
    /// account). `None` means the sender's user object could not be read, so
    /// the answer is unknown — the same case that leaves `sender` as
    /// `"Unknown"`. Never `false` on a guess: a display name ending in "bot"
    /// is not a marker.
    #[serde(default)]
    pub sender_is_bot: Option<bool>,
    /// The message's words, or what it carries in brackets, its caption in the
    /// measures' place (`[Voice: 0:42]`, `[Voice: <caption>]`). Consumers store
    /// it as the message's body: README → *A message's `text`, and its caption*.
    pub text: String,
    /// The formatting of `text` as Telegram's entities give it: bold, italic,
    /// strikethrough, code and link words, in bytes of `text`. Absent when
    /// there is none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<TextMark>,
    pub date: String,
    #[serde(skip)]
    pub timestamp: i32,
    pub is_outgoing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    pub is_downloadable: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub download_files: Vec<MessageFileRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<MessageContentDetails>,
    /// The id of the message this one replies to, in THIS message's chat. Absent
    /// for a non-reply, and also for a reply this chat cannot resolve: a reply to
    /// a message in another chat, into an unknown chat, or to a story. A consumer
    /// keys a Telegram message on (chat_id, id), so a bare id pointing into another
    /// chat would thread the reply onto an unrelated message (`reply_in_chat`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<i64>,
    /// The album this message is a part of, the same id on every part (since
    /// 0.25.0). Absent for a message in none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_album_id: Option<i64>,
    /// The message's reactions as TDLib holds them, one entry per emoji. Absent
    /// when there are none. Paid reactions are left out, and so is a custom
    /// emoji TDLib cannot name a standard emoji for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<MessageReactionInfo>,
}

impl PlainText for MessageInfo {
    fn to_plain_text(&self) -> String {
        let sender = if self.is_outgoing {
            "You".blue().to_string()
        } else {
            if let Some(id) = self.sender_id {
                format!("{} ({})", self.sender.green(), id)
            } else {
                self.sender.green().to_string()
            }
        };
        let line = format!("[{}] {}: {}", self.date.dimmed(), sender, self.text);
        if self.reactions.is_empty() {
            return line;
        }
        let reactions: Vec<String> = self
            .reactions
            .iter()
            .map(|r| {
                let own = if r.chosen { " (you)" } else { "" };
                format!("{} {}{own}", r.emoji, r.count)
            })
            .collect();
        format!("{line}  [{}]", reactions.join(", "))
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    Downloaded,
    SkippedSameHash,
    RenamedConflict,
    Failed,
    NoDownloadableMedia,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadedFileResult {
    pub file_id: i32,
    pub is_primary: bool,
    pub status: DownloadStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub size_bytes: i64,
    pub expected_size_bytes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadReport {
    pub chat_id: i64,
    pub message_id: i64,
    pub status: DownloadStatus,
    pub output_dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<MessageContentDetails>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<DownloadedFileResult>,
}

impl PlainText for DownloadReport {
    fn to_plain_text(&self) -> String {
        let mut lines = vec![
            format!(
                "chat={} message={} status={:?}",
                self.chat_id, self.message_id, self.status
            ),
            format!("output={}", self.output_dir),
        ];

        for file in &self.files {
            let mut line = format!("file_id={} status={:?}", file.file_id, file.status);
            if let Some(path) = &file.saved_path {
                line.push_str(&format!(" path={path}"));
            }
            if let Some(name) = &file.file_name {
                line.push_str(&format!(" name={name}"));
            }
            lines.push(line);
        }

        lines.join("\n")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserInfo {
    pub id: i64,
    pub first_name: String,
    pub last_name: String,
    /// Telegram's `userTypeBot` marker. `None` only when the value is unknown,
    /// e.g. a payload from a `tg serve` older than 0.4.4.
    #[serde(default)]
    pub is_bot: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
}

impl PlainText for UserInfo {
    fn to_plain_text(&self) -> String {
        let mut parts = vec![format!("ID: {}", self.id)];
        let name = if self.last_name.is_empty() {
            self.first_name.clone()
        } else {
            format!("{} {}", self.first_name, self.last_name)
        };
        parts.push(format!("Name: {}", name));
        if let Some(ref username) = self.username {
            parts.push(format!("Username: @{}", username));
        }
        if let Some(ref phone) = self.phone {
            parts.push(format!("Phone: {}", phone));
        }
        parts.join("\n")
    }
}

/// One album element Telegram CONFIRMED, with the real id it went out under.
///
/// `index` is the element's position in the request's `files` array, which is
/// the only join key a caller has: it materialised those files itself, so an
/// index plus "delivered" is enough to record what arrived and to resend only
/// the rest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveredElement {
    pub index: usize,
    pub message_id: i64,
}

/// One element Telegram reported as FAILED. Nothing was delivered for it, so
/// it is the only class a retry may repeat without risking a duplicate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedElement {
    pub index: usize,
    pub error: String,
}

/// The per-element delivery record of a media send.
///
/// A `send` with `files` queues one INDEPENDENT Telegram message per element
/// and each is confirmed separately, so "the send failed" is not a fact about
/// the message: elements already confirmed are in the recipient's chat and no
/// later report takes them back. Collapsing that into a flat failure is what
/// makes a caller's retry deliver them twice, so every outcome of a media send
/// carries this record — on success, and on a failure alongside the error.
///
/// The three lists are disjoint and together cover every element of the
/// request, because the action a caller must take differs for each:
/// `delivered` must never be resent, `failed` is safe to resend, and
/// `unconfirmed` is neither — TDLib may still be uploading, so a blind retry
/// there is a possible duplicate rather than a repair.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaElements {
    /// Every element Telegram confirmed, ascending by index. These messages
    /// ARE in the recipient's chat.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivered: Vec<DeliveredElement>,
    /// Every element Telegram reported as failed, ascending by index.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<FailedElement>,
    /// The indices whose outcome had not arrived when the wait for it ended:
    /// its time ran out, `tg` was stopped, or TDLib closed. Bare indices because
    /// there is nothing else to say about them: no id, and no error either.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unconfirmed: Vec<usize>,
}

/// What a media send delivered when it could NOT deliver everything.
///
/// Carried on the failure response beside the error, because the serve
/// protocol's `{"ok": false, "error": "..."}` has nowhere else to put it — and
/// a failure that cannot say what arrived is one a caller has to guess about.
/// Deliberately not a [`SendResult`]: there is no single `message_id` for a
/// send that did not complete, and inventing one is the laundered success the
/// media path exists to avoid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartialSendResult {
    pub chat_id: i64,
    pub elements: MediaElements,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendResult {
    pub message_id: i64,
    pub chat_id: i64,
    /// The message this one was sent as a native reply to, present only when
    /// TDLib CONFIRMED it attached that reply. Absent on an ordinary send (whose
    /// wire shape is unchanged) — and absent on a send that asked for a reply and
    /// did not get one, which is the one case a caller must be able to tell apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<i64>,
    /// The per-element record of a media send. `None` — and absent from the
    /// JSON — for a text send, which has no element to report on and whose
    /// wire shape must stay byte-identical to the pre-`files` contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elements: Option<MediaElements>,
}

impl SendResult {
    /// A send that is one message with one id: the text path, and the bot path.
    pub fn single(message_id: i64, chat_id: i64) -> Self {
        Self {
            message_id,
            chat_id,
            reply_to_message_id: None,
            elements: None,
        }
    }

    /// Record the reply TDLib confirmed (see `reply_to_message_id`).
    pub fn replying(mut self, reply_to_message_id: Option<i64>) -> Self {
        self.reply_to_message_id = reply_to_message_id;
        self
    }
}

/// What `react` did, read back from the message after Telegram answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactResult {
    pub chat_id: i64,
    pub message_id: i64,
    /// The emoji in the form Telegram holds it, which may differ from the one
    /// asked for by a variation selector. Empty when the request took back
    /// every reaction of the account without naming one.
    pub emoji: String,
    /// The account's reaction with that emoji is on the message. Always what
    /// the request asked for: a read-back that disagrees is an error.
    pub chosen: bool,
}

impl PlainText for ReactResult {
    fn to_plain_text(&self) -> String {
        if self.chosen {
            format!("Reacted {} to message {}", self.emoji, self.message_id)
        } else if self.emoji.is_empty() {
            format!("No reaction left on message {}", self.message_id)
        } else {
            format!(
                "Reaction {} removed from message {}",
                self.emoji, self.message_id
            )
        }
    }
}

/// What `delete_chat`, `report_chat` and `leave_chat` answer when they are
/// done: the chat and, in `code`, what became of it. Their refusals are
/// failures with a `code` of their own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatActResult {
    pub chat_id: i64,
    pub code: String,
}

impl ChatActResult {
    fn new(chat_id: i64, code: &str) -> Self {
        Self {
            chat_id,
            code: code.to_string(),
        }
    }

    /// `delete_chat` deleted the chat.
    pub fn deleted(chat_id: i64) -> Self {
        Self::new(chat_id, "deleted")
    }

    /// `report_chat`: Telegram took the spam report.
    pub fn reported(chat_id: i64) -> Self {
        Self::new(chat_id, "reported")
    }

    /// `report_chat`: the chat offers no spam report, so nothing was
    /// reported. No failure: the caller goes on to block and delete.
    pub fn not_reportable(chat_id: i64) -> Self {
        Self::new(chat_id, "not_reportable")
    }

    /// `leave_chat`: the account left the group.
    pub fn left(chat_id: i64) -> Self {
        Self::new(chat_id, "left")
    }
}

impl PlainText for ChatActResult {
    fn to_plain_text(&self) -> String {
        let chat = self.chat_id;
        match self.code.as_str() {
            "deleted" => format!("Chat {chat} deleted"),
            "reported" => format!("Chat {chat} reported as spam"),
            "not_reportable" => {
                format!("Chat {chat} offers no spam report; nothing was reported")
            }
            "left" => format!("Left chat {chat}"),
            other => format!("Chat {chat}: {other}"),
        }
    }
}

/// What `block` answers: the sender and, in `code`, `blocked` or
/// `unblocked`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockResult {
    pub sender_id: i64,
    pub code: String,
}

impl BlockResult {
    pub fn new(sender_id: i64, blocked: bool) -> Self {
        Self {
            sender_id,
            code: if blocked { "blocked" } else { "unblocked" }.to_string(),
        }
    }
}

impl PlainText for BlockResult {
    fn to_plain_text(&self) -> String {
        format!("Sender {} {}", self.sender_id, self.code)
    }
}

impl PlainText for SendResult {
    fn to_plain_text(&self) -> String {
        format!("Message sent (id: {})", self.message_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_format_from_json_flag() {
        assert_eq!(OutputFormat::from_json_flag(true), OutputFormat::Json);
        assert_eq!(OutputFormat::from_json_flag(false), OutputFormat::Plain);
    }

    #[test]
    fn chat_info_plain_text() {
        let chat = ChatInfo {
            id: 123456789,
            name: "John Doe".to_string(),
            is_bot: Some(false),
            is_channel: false,
            unread_count: 0,
            last_message: None,
            archived: None,
        };
        let text = chat.to_plain_text();
        assert!(text.contains("123456789"));
        assert!(text.contains("John Doe"));
    }

    #[test]
    fn chat_info_plain_text_with_unread() {
        let chat = ChatInfo {
            id: 123456789,
            name: "John Doe".to_string(),
            is_bot: Some(false),
            is_channel: false,
            unread_count: 5,
            last_message: None,
            archived: None,
        };
        let text = chat.to_plain_text();
        assert!(text.contains("123456789"));
        assert!(text.contains("John Doe"));
        assert!(text.contains("5"));
    }

    #[test]
    fn chat_info_json() {
        let chat = ChatInfo {
            id: 123456789,
            name: "John Doe".to_string(),
            is_bot: Some(false),
            is_channel: false,
            unread_count: 5,
            last_message: Some("Hello".to_string()),
            archived: None,
        };
        let json = serde_json::to_string(&chat).unwrap();
        assert!(json.contains("\"id\":123456789"));
        assert!(json.contains("\"name\":\"John Doe\""));
        assert!(json.contains("\"is_channel\":false"));
        assert!(json.contains("\"unread_count\":5"));
        assert!(json.contains("\"last_message\":\"Hello\""));
    }

    #[test]
    fn chat_info_json_marks_a_channel() {
        let chat = ChatInfo {
            id: -1001234567890,
            name: "Town Feed".to_string(),
            is_bot: None,
            is_channel: true,
            unread_count: 3,
            last_message: Some("Road works on Mill Lane".to_string()),
            archived: None,
        };
        assert_eq!(
            serde_json::to_string(&chat).unwrap(),
            r#"{"id":-1001234567890,"name":"Town Feed","is_bot":null,"is_channel":true,"unread_count":3,"last_message":"Road works on Mill Lane"}"#
        );
    }

    #[test]
    fn chat_info_json_says_where_a_listed_chat_lives() {
        let chat = ChatInfo {
            id: 42,
            name: "Old Classmate".to_string(),
            is_bot: Some(false),
            is_channel: false,
            unread_count: 0,
            last_message: None,
            archived: Some(true),
        };
        assert_eq!(
            serde_json::to_string(&chat).unwrap(),
            r#"{"id":42,"name":"Old Classmate","is_bot":false,"is_channel":false,"unread_count":0,"archived":true}"#
        );
        let older: ChatInfo = serde_json::from_str(
            r#"{"id":42,"name":"Old Classmate","is_bot":false,"is_channel":false,"unread_count":0}"#,
        )
        .unwrap();
        assert_eq!(older.archived, None);
    }

    #[test]
    fn chat_info_json_no_last_message() {
        let chat = ChatInfo {
            id: 123456789,
            name: "John Doe".to_string(),
            is_bot: Some(false),
            is_channel: false,
            unread_count: 0,
            last_message: None,
            archived: None,
        };
        let json = serde_json::to_string(&chat).unwrap();
        assert!(!json.contains("last_message"));
    }

    #[test]
    fn contact_info_plain_text() {
        let contact = ContactInfo {
            id: 123456789,
            name: "John Doe".to_string(),
            is_bot: Some(false),
            username: Some("johndoe".to_string()),
            phone: Some("+1234567890".to_string()),
        };
        let text = contact.to_plain_text();
        assert!(text.contains("John Doe"));
        assert!(text.contains("@johndoe"));
        assert!(text.contains("123456789"));
        assert!(text.contains("+1234567890"));
    }

    #[test]
    fn contact_info_plain_text_no_optional_fields() {
        let contact = ContactInfo {
            id: 123456789,
            name: "John Doe".to_string(),
            is_bot: Some(false),
            username: None,
            phone: None,
        };
        let text = contact.to_plain_text();
        assert!(text.contains("John Doe"));
        assert!(text.contains("123456789"));
        assert!(text.contains("-")); // placeholder for missing fields
    }

    #[test]
    fn contact_info_json() {
        let contact = ContactInfo {
            id: 123456789,
            name: "John Doe".to_string(),
            is_bot: Some(false),
            username: Some("johndoe".to_string()),
            phone: Some("+1234567890".to_string()),
        };
        let json = serde_json::to_string(&contact).unwrap();
        assert!(json.contains("\"id\":123456789"));
        assert!(json.contains("\"name\":\"John Doe\""));
        assert!(json.contains("\"username\":\"johndoe\""));
        assert!(json.contains("\"phone\":\"+1234567890\""));
    }

    #[test]
    fn contact_info_json_no_optional_fields() {
        let contact = ContactInfo {
            id: 123456789,
            name: "John Doe".to_string(),
            is_bot: Some(false),
            username: None,
            phone: None,
        };
        let json = serde_json::to_string(&contact).unwrap();
        assert!(json.contains("\"id\":123456789"));
        assert!(json.contains("\"name\":\"John Doe\""));
        assert!(!json.contains("username")); // should be skipped
        assert!(!json.contains("phone")); // should be skipped
    }

    #[test]
    fn message_info_plain_text_incoming() {
        let msg = MessageInfo {
            id: 1,
            chat_id: 123,
            sender_id: Some(400),
            sender: "John".to_string(),
            sender_is_bot: Some(false),
            text: "Hello!".to_string(),
            marks: vec![],
            date: "2024-01-01 12:00".to_string(),
            timestamp: 0,
            is_outgoing: false,
            edit_date: None,
            content_type: None,
            is_downloadable: false,
            download_files: vec![],
            content: None,
            reply_to_message_id: None,
            media_album_id: None,
            reactions: vec![],
        };
        let text = msg.to_plain_text();
        assert!(text.contains("2024-01-01 12:00"));
        assert!(text.contains("John"));
        assert!(text.contains("(400)"));
        assert!(text.contains("Hello!"));
    }

    #[test]
    fn message_info_plain_text_outgoing() {
        let msg = MessageInfo {
            id: 1,
            chat_id: 123,
            sender_id: Some(500),
            sender: "Me".to_string(),
            sender_is_bot: Some(false),
            text: "Hi there!".to_string(),
            marks: vec![],
            date: "2024-01-01 12:00".to_string(),
            timestamp: 0,
            is_outgoing: true,
            edit_date: None,
            content_type: None,
            is_downloadable: false,
            download_files: vec![],
            content: None,
            reply_to_message_id: None,
            media_album_id: None,
            reactions: vec![],
        };
        let text = msg.to_plain_text();
        assert!(text.contains("You"));
        assert!(text.contains("Hi there!"));
    }

    #[test]
    fn message_info_json_carries_the_bot_marker() {
        let msg = MessageInfo {
            id: 1,
            chat_id: 93372553,
            sender_id: Some(93372553),
            sender: "BotFather".to_string(),
            sender_is_bot: Some(true),
            text: "/start".to_string(),
            marks: vec![],
            date: "2024-01-01 12:00".to_string(),
            timestamp: 0,
            is_outgoing: false,
            edit_date: None,
            content_type: None,
            is_downloadable: false,
            download_files: vec![],
            content: None,
            reply_to_message_id: None,
            media_album_id: None,
            reactions: vec![],
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"sender_is_bot\":true"));
    }

    #[test]
    fn message_info_json_reports_an_unreadable_sender_as_null() {
        // A sender we could not look up must not read as "not a bot".
        let msg = MessageInfo {
            id: 1,
            chat_id: 123,
            sender_id: Some(400),
            sender: "Unknown".to_string(),
            sender_is_bot: None,
            text: "Hello!".to_string(),
            marks: vec![],
            date: "2024-01-01 12:00".to_string(),
            timestamp: 0,
            is_outgoing: false,
            edit_date: None,
            content_type: None,
            is_downloadable: false,
            download_files: vec![],
            content: None,
            reply_to_message_id: None,
            media_album_id: None,
            reactions: vec![],
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"sender_is_bot\":null"));
    }

    #[test]
    fn message_info_without_the_bot_marker_deserialises_as_unknown() {
        // Payload from a `tg serve` older than 0.4.4: the key is absent, and
        // the gap must survive as `None` rather than collapse to `false`.
        let json = r#"{
            "id": 1,
            "chat_id": 123,
            "sender_id": 400,
            "sender": "John",
            "text": "Hello!",
            "date": "2024-01-01 12:00",
            "is_outgoing": false,
            "is_downloadable": false
        }"#;
        let msg: MessageInfo = serde_json::from_str(json).unwrap();
        assert_eq!(msg.sender_is_bot, None);
    }

    #[test]
    fn chat_info_without_the_bot_marker_deserialises_as_unknown() {
        let json = r#"{"id": 1, "name": "John Doe", "unread_count": 0}"#;
        let chat: ChatInfo = serde_json::from_str(json).unwrap();
        assert_eq!(chat.is_bot, None);
    }

    #[test]
    fn chat_info_without_the_channel_marker_deserialises_as_not_a_channel() {
        // Row from a `tg serve` older than 0.13.0: the key is absent.
        let json = r#"{"id": 1, "name": "John Doe", "unread_count": 0}"#;
        let chat: ChatInfo = serde_json::from_str(json).unwrap();
        assert!(!chat.is_channel);
    }

    #[test]
    fn user_info_without_the_bot_marker_deserialises_as_unknown() {
        let json = r#"{"id": 1, "first_name": "John", "last_name": "Doe"}"#;
        let user: UserInfo = serde_json::from_str(json).unwrap();
        assert_eq!(user.is_bot, None);
    }

    #[test]
    fn contact_content_without_usernames_deserialises_with_none() {
        // A contact's content from a `tg serve` older than 0.20.0: the key is absent.
        let json = r#"{"kind": "contact", "phone_number": "+15555550147", "first_name": "Olga",
            "last_name": "Marsh", "user_id": 777000123, "vcard": null}"#;
        match serde_json::from_str(json).unwrap() {
            MessageContentDetails::Contact { usernames, .. } => assert!(usernames.is_empty()),
            other => panic!("not a contact: {other:?}"),
        }
    }

    #[test]
    fn contact_info_without_the_bot_marker_deserialises_as_unknown() {
        let json = r#"{"id": 1, "name": "John Doe"}"#;
        let contact: ContactInfo = serde_json::from_str(json).unwrap();
        assert_eq!(contact.is_bot, None);
    }

    #[test]
    fn print_messages_table_renders_without_panic() {
        let msgs = vec![MessageInfo {
            id: 1,
            chat_id: 123,
            sender_id: Some(400),
            sender: "John".to_string(),
            sender_is_bot: Some(false),
            text: "[Photo: 720x1280]".to_string(),
            marks: vec![],
            date: "2026-02-25T17:45:12Z".to_string(),
            timestamp: 0,
            is_outgoing: false,
            edit_date: None,
            content_type: Some("photo".to_string()),
            is_downloadable: true,
            download_files: vec![],
            content: None,
            reply_to_message_id: None,
            media_album_id: None,
            reactions: vec![],
        }];

        print_messages_table(&msgs);
    }

    #[test]
    fn messages_table_contains_expected_columns_and_values() {
        let msgs = vec![MessageInfo {
            id: 42,
            chat_id: 123,
            sender_id: Some(300),
            sender: "Alice".to_string(),
            sender_is_bot: Some(false),
            text: "[Emoji: 😀]".to_string(),
            marks: vec![],
            date: "2026-02-25T17:45:12Z".to_string(),
            timestamp: 0,
            is_outgoing: false,
            edit_date: None,
            content_type: Some("emoji".to_string()),
            is_downloadable: true,
            download_files: vec![],
            content: None,
            reply_to_message_id: None,
            media_album_id: None,
            reactions: vec![],
        }];

        let table = messages_table_string(&msgs);
        assert!(table.contains("Message ID"));
        assert!(table.contains("Timestamp"));
        assert!(table.contains("Sender"));
        assert!(table.contains("Message"));
        assert!(table.contains("42"));
        assert!(table.contains("2026-02-25T17:45:12Z"));
        assert!(table.contains("Alice (300)"));
        assert!(table.contains("[Emoji: 😀]"));
    }

    #[test]
    fn message_info_json_includes_additive_fields() {
        let msg = MessageInfo {
            id: 1,
            chat_id: 123,
            sender_id: Some(300),
            sender: "Alice".to_string(),
            sender_is_bot: Some(false),
            text: "Audio: Song".to_string(),
            marks: vec![],
            date: "1h ago".to_string(),
            timestamp: 0,
            is_outgoing: false,
            edit_date: None,
            content_type: Some("audio".to_string()),
            is_downloadable: true,
            download_files: vec![MessageFileRef {
                file_id: 10,
                is_primary: true,
                role: Some("main".to_string()),
                file_name: Some("song.mp3".to_string()),
                mime_type: Some("audio/mpeg".to_string()),
                size_bytes: 100,
                expected_size_bytes: 100,
                local_path: Some("/tmp/song.mp3".to_string()),
                remote_id: Some("remote".to_string()),
                remote_unique_id: Some("uniq".to_string()),
                can_be_downloaded: true,
                is_downloaded: true,
            }],
            content: Some(MessageContentDetails::Audio {
                title: Some("Song".to_string()),
                performer: Some("Artist".to_string()),
                duration_seconds: 120,
                caption: None,
                file_name: Some("song.mp3".to_string()),
                mime_type: Some("audio/mpeg".to_string()),
            }),
            reply_to_message_id: None,
            media_album_id: None,
            reactions: vec![],
        };

        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"chat_id\":123"));
        assert!(json.contains("\"sender_id\":300"));
        assert!(json.contains("\"content_type\":\"audio\""));
        assert!(json.contains("\"is_downloadable\":true"));
        assert!(json.contains("\"download_files\""));
        assert!(json.contains("\"kind\":\"audio\""));
    }

    #[test]
    fn anonymous_sender_has_null_sender_id_in_json() {
        let msg = MessageInfo {
            id: 1,
            chat_id: -1001234567890,
            sender_id: None,
            sender: "Tech Channel".to_string(),
            sender_is_bot: Some(false),
            text: "Channel announcement".to_string(),
            marks: vec![],
            date: "2024-01-01 12:00".to_string(),
            timestamp: 0,
            is_outgoing: false,
            edit_date: None,
            content_type: None,
            is_downloadable: false,
            download_files: vec![],
            content: None,
            reply_to_message_id: None,
            media_album_id: None,
            reactions: vec![],
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"sender_id\":null"));
        assert!(json.contains("\"sender\":\"Tech Channel\""));
    }

    #[test]
    fn anonymous_sender_plain_text_omits_id() {
        let msg = MessageInfo {
            id: 1,
            chat_id: -1001234567890,
            sender_id: None,
            sender: "Tech Channel".to_string(),
            sender_is_bot: Some(false),
            text: "Channel announcement".to_string(),
            marks: vec![],
            date: "2024-01-01 12:00".to_string(),
            timestamp: 0,
            is_outgoing: false,
            edit_date: None,
            content_type: None,
            is_downloadable: false,
            download_files: vec![],
            content: None,
            reply_to_message_id: None,
            media_album_id: None,
            reactions: vec![],
        };
        let text = msg.to_plain_text();
        assert!(text.contains("Tech Channel"));
        assert!(!text.contains("("));
    }

    #[test]
    fn download_report_json_contains_absolute_paths() {
        let report = DownloadReport {
            chat_id: 123,
            message_id: 456,
            status: DownloadStatus::Downloaded,
            output_dir: "/tmp".to_string(),
            content_type: Some("video".to_string()),
            content: Some(MessageContentDetails::Video {
                width: 1920,
                height: 1080,
                duration_seconds: 42,
                caption: None,
                file_name: Some("clip.mp4".to_string()),
                mime_type: Some("video/mp4".to_string()),
                has_spoiler: false,
                is_secret: false,
                supports_streaming: true,
            }),
            files: vec![DownloadedFileResult {
                file_id: 99,
                is_primary: true,
                status: DownloadStatus::Downloaded,
                role: Some("main".to_string()),
                file_name: Some("clip.mp4".to_string()),
                mime_type: Some("video/mp4".to_string()),
                size_bytes: 12,
                expected_size_bytes: 12,
                source_path: Some("/var/cache/clip.mp4".to_string()),
                saved_path: Some("/tmp/clip.mp4".to_string()),
                note: None,
            }],
        };
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("\"output_dir\":\"/tmp\""));
        assert!(json.contains("\"saved_path\":\"/tmp/clip.mp4\""));
        assert!(json.contains("\"kind\":\"video\""));
        assert!(json.contains("\"width\":1920"));
    }

    #[test]
    fn message_info_json_edit_date_none_is_omitted() {
        let msg = MessageInfo {
            id: 1,
            chat_id: 123,
            sender_id: Some(300),
            sender: "Alice".to_string(),
            sender_is_bot: Some(false),
            text: "Hello".to_string(),
            marks: vec![],
            date: "2024-01-01T00:00:00Z".to_string(),
            timestamp: 0,
            is_outgoing: false,
            edit_date: None,
            content_type: None,
            is_downloadable: false,
            download_files: vec![],
            content: None,
            reply_to_message_id: None,
            media_album_id: None,
            reactions: vec![],
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(!json.contains("edit_date"));
    }

    #[test]
    fn message_info_json_edit_date_some_is_included() {
        let msg = MessageInfo {
            id: 1,
            chat_id: 123,
            sender_id: Some(300),
            sender: "Alice".to_string(),
            sender_is_bot: Some(false),
            text: "Hello (edited)".to_string(),
            marks: vec![],
            date: "2024-01-01T00:00:00Z".to_string(),
            timestamp: 0,
            is_outgoing: false,
            edit_date: Some("2024-01-01T00:05:00Z".to_string()),
            content_type: None,
            is_downloadable: false,
            download_files: vec![],
            content: None,
            reply_to_message_id: None,
            media_album_id: None,
            reactions: vec![],
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"edit_date\":\"2024-01-01T00:05:00Z\""));
    }

    #[test]
    fn marks_are_left_out_when_empty_and_written_in_bytes_when_not() {
        let mut msg = replying(None);
        let json = serde_json::to_string(&msg).unwrap();
        assert!(!json.contains("marks"));

        msg.marks = vec![TextMark {
            kind: MarkKind::Link,
            at: 4,
            len: 3,
            url: Some("https://example.com".to_string()),
        }];
        let json = serde_json::to_string(&msg).unwrap();
        assert!(
            json.contains(r#""marks":[{"k":"link","at":4,"len":3,"url":"https://example.com"}]"#)
        );
        let back: MessageInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back.marks, msg.marks);
    }

    fn replying(reply_to_message_id: Option<i64>) -> MessageInfo {
        MessageInfo {
            id: 89_508_544_512,
            chat_id: -1_001_666_847_309,
            sender_id: Some(300),
            sender: "Alice".to_string(),
            sender_is_bot: Some(false),
            text: "Agreed".to_string(),
            marks: vec![],
            date: "2024-01-01T00:00:00Z".to_string(),
            timestamp: 0,
            is_outgoing: false,
            edit_date: None,
            content_type: Some("text".to_string()),
            is_downloadable: false,
            download_files: vec![],
            content: None,
            reply_to_message_id,
            media_album_id: None,
            reactions: vec![],
        }
    }

    #[test]
    fn message_info_json_names_its_album_and_omits_none() {
        let mut part = replying(None);
        part.media_album_id = Some(13_782_915_562_416_839);
        let json = serde_json::to_value(&part).unwrap();
        assert_eq!(json["media_album_id"], 13_782_915_562_416_839_i64);
        // Through the serve proxy, as the reply target is.
        let proxied: MessageInfo = serde_json::from_value(json).unwrap();
        assert_eq!(proxied.media_album_id, Some(13_782_915_562_416_839));

        let single = serde_json::to_value(replying(None)).unwrap();
        assert!(single.get("media_album_id").is_none());
    }

    #[test]
    fn a_poll_from_an_older_tg_reads_without_options() {
        let older = serde_json::json!({
            "kind": "poll", "question": "Lunch?", "option_count": 2, "total_voter_count": 4,
            "is_anonymous": true, "is_closed": false, "poll_type": "regular",
        });
        let poll: MessageContentDetails = serde_json::from_value(older).unwrap();
        let again = serde_json::to_value(&poll).unwrap();
        assert!(again.get("options").is_none(), "{again}");
    }

    #[test]
    fn message_info_json_carries_the_reply_target() {
        // Mycelium threads Telegram messages by reading exactly this key.
        let json = serde_json::to_value(replying(Some(89_495_961_500))).unwrap();
        assert_eq!(json["reply_to_message_id"], 89_495_961_500_i64);
    }

    #[test]
    fn message_info_json_omits_the_reply_target_of_a_non_reply() {
        let json = serde_json::to_value(replying(None)).unwrap();
        assert!(json.get("reply_to_message_id").is_none());
    }

    #[test]
    fn message_info_reply_target_survives_the_serve_proxy() {
        // `tg messages` / `tg sync` inside the container answer through the serve
        // daemon, so the CLI DESERIALISES the daemon's messages and prints them
        // again: a field the struct does not read is silently dropped there.
        let daemon = serde_json::to_string(&replying(Some(89_495_961_500))).unwrap();
        let proxied: MessageInfo = serde_json::from_str(&daemon).unwrap();
        assert_eq!(proxied.reply_to_message_id, Some(89_495_961_500));
    }

    /// A group message with two reactions: a thumbs-up by the account and two
    /// other people, and a bare heart (Telegram's form: no variation selector)
    /// by a channel.
    fn reacted() -> MessageInfo {
        let mut msg = replying(None);
        msg.reactions = vec![
            MessageReactionInfo {
                emoji: "👍".to_string(),
                count: 3,
                chosen: true,
                recent_senders: vec![
                    ReactionSender {
                        id: Some(5_550_101),
                        name: Some("Giulia Ferraro".to_string()),
                    },
                    ReactionSender {
                        id: Some(5_550_102),
                        name: None,
                    },
                ],
            },
            MessageReactionInfo {
                emoji: "\u{2764}".to_string(),
                count: 12,
                chosen: false,
                recent_senders: vec![ReactionSender {
                    id: None,
                    name: Some("Tavola News".to_string()),
                }],
            },
        ];
        msg
    }

    #[test]
    fn message_info_plain_text_names_the_reactions() {
        // `tg message` without --json is one line for a person: the reactions
        // follow the text, the account's own marked.
        let text = reacted().to_plain_text();
        assert!(
            text.ends_with("Agreed  [👍 3 (you), \u{2764} 12]"),
            "{text}"
        );
        // And nothing follows a message without any.
        assert!(replying(None).to_plain_text().ends_with("Agreed"));
    }

    #[test]
    fn message_info_json_lists_reactions_per_emoji() {
        // The shape Mycelium projects into message_reactions: one entry per
        // emoji with its total, whether one is the account's own, and the other
        // people Telegram names.
        let json = serde_json::to_value(reacted()).unwrap();
        assert_eq!(
            json["reactions"],
            serde_json::json!([
                {
                    "emoji": "👍",
                    "count": 3,
                    "chosen": true,
                    "recent_senders": [
                        {"id": 5_550_101, "name": "Giulia Ferraro"},
                        {"id": 5_550_102},
                    ],
                },
                {
                    "emoji": "\u{2764}",
                    "count": 12,
                    "chosen": false,
                    "recent_senders": [{"id": null, "name": "Tavola News"}],
                },
            ])
        );
    }

    #[test]
    fn message_info_json_omits_reactions_when_there_are_none() {
        let json = serde_json::to_value(replying(None)).unwrap();
        assert!(json.get("reactions").is_none(), "{json}");
    }

    #[test]
    fn a_reaction_nobody_is_named_for_keeps_an_empty_sender_list() {
        // A large group gives a count alone. `recent_senders` stays in the JSON
        // so a consumer reads it on every reaction.
        let mut msg = replying(None);
        msg.reactions = vec![MessageReactionInfo {
            emoji: "🔥".to_string(),
            count: 40,
            chosen: false,
            recent_senders: vec![],
        }];
        let json = serde_json::to_value(msg).unwrap();
        assert_eq!(
            json["reactions"][0],
            serde_json::json!({"emoji": "🔥", "count": 40, "chosen": false, "recent_senders": []})
        );
    }

    #[test]
    fn message_info_reactions_survive_the_serve_proxy() {
        // `tg message` and `tg sync` inside the container print what the serve
        // daemon answered after deserialising it: a field the struct does not
        // read back is dropped there.
        let daemon = serde_json::to_string(&reacted()).unwrap();
        let proxied: MessageInfo = serde_json::from_str(&daemon).unwrap();
        assert_eq!(proxied.reactions, reacted().reactions);
        assert_eq!(serde_json::to_string(&proxied).unwrap(), daemon);
    }

    #[test]
    fn message_info_from_a_daemon_without_reactions_reads_as_none() {
        // Payload from a `tg serve` older than 0.12.0: the key is absent.
        let json = r#"{
            "id": 1,
            "chat_id": 123,
            "sender_id": 400,
            "sender": "John",
            "sender_is_bot": false,
            "text": "Hello!",
            "date": "2024-01-01 12:00",
            "is_outgoing": false,
            "is_downloadable": false
        }"#;
        let msg: MessageInfo = serde_json::from_str(json).unwrap();
        assert!(msg.reactions.is_empty());
    }

    #[test]
    fn react_result_has_the_documented_shape() {
        let result = ReactResult {
            chat_id: -1_009_876_543_210,
            message_id: 918 << 20,
            emoji: "\u{2764}".to_string(),
            chosen: true,
        };
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            serde_json::json!({
                "chat_id": -1_009_876_543_210_i64,
                "message_id": 918_i64 << 20,
                "emoji": "\u{2764}",
                "chosen": true,
            })
        );
    }

    #[test]
    fn message_info_from_a_daemon_without_reply_targets_reads_as_no_reply() {
        // Payload from a `tg serve` older than 0.8.0: the key is absent.
        let json = r#"{
            "id": 1,
            "chat_id": 123,
            "sender_id": 400,
            "sender": "John",
            "sender_is_bot": false,
            "text": "Hello!",
            "date": "2024-01-01 12:00",
            "is_outgoing": false,
            "is_downloadable": false
        }"#;
        let msg: MessageInfo = serde_json::from_str(json).unwrap();
        assert_eq!(msg.reply_to_message_id, None);
    }

    #[test]
    fn send_result_plain_text() {
        let result = SendResult::single(12345, 67890);
        assert_eq!(result.to_plain_text(), "Message sent (id: 12345)");
    }

    #[test]
    fn send_result_json() {
        let result = SendResult::single(12345, 67890);
        let json = serde_json::to_string(&result).unwrap();
        assert!(json.contains("\"message_id\":12345"));
        assert!(json.contains("\"chat_id\":67890"));
    }

    #[test]
    fn a_text_send_result_carries_no_per_element_data() {
        // The back-compat guarantee on the result side: a text send's JSON is
        // exactly the two keys it has always had. A caller that switches on
        // `elements` being present is reading "this was a media send", so the
        // key must never appear on a send that had no elements.
        let json = serde_json::to_value(SendResult::single(12345, 67890)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"message_id": 12345, "chat_id": 67890})
        );
    }

    #[test]
    fn an_old_clients_send_result_still_deserialises() {
        // `serve_client::send_request` parses the result with a bare
        // `from_value`, so every new field has to be optional: a daemon that
        // answers without `elements` must still parse, and so must one that
        // answers with it.
        let plain: SendResult =
            serde_json::from_value(serde_json::json!({"message_id": 7, "chat_id": 9})).unwrap();
        assert!(plain.elements.is_none());

        let media: SendResult = serde_json::from_value(serde_json::json!({
            "message_id": 900,
            "chat_id": 42,
            "elements": {"delivered": [{"index": 0, "message_id": 900}]}
        }))
        .unwrap();
        assert_eq!(
            media.elements.unwrap().delivered,
            vec![DeliveredElement {
                index: 0,
                message_id: 900
            }]
        );
    }

    #[test]
    fn a_media_send_result_names_every_delivered_element() {
        let result = SendResult {
            message_id: 900,
            chat_id: 42,
            reply_to_message_id: None,
            elements: Some(MediaElements {
                delivered: vec![
                    DeliveredElement {
                        index: 0,
                        message_id: 900,
                    },
                    DeliveredElement {
                        index: 1,
                        message_id: 901,
                    },
                ],
                ..Default::default()
            }),
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "message_id": 900,
                "chat_id": 42,
                "elements": {"delivered": [
                    {"index": 0, "message_id": 900},
                    {"index": 1, "message_id": 901},
                ]},
            })
        );
        // The empty classes are omitted rather than serialised as `[]`: on a
        // clean send there is nothing failed and nothing unconfirmed to act on.
        assert!(!json["elements"].as_object().unwrap().contains_key("failed"));
    }

    #[test]
    fn a_partial_send_result_reports_delivered_beside_the_failure() {
        let partial = PartialSendResult {
            chat_id: 42,
            elements: MediaElements {
                delivered: vec![DeliveredElement {
                    index: 0,
                    message_id: 900,
                }],
                failed: vec![FailedElement {
                    index: 1,
                    error: "PHOTO_INVALID_DIMENSIONS".to_string(),
                }],
                unconfirmed: vec![2],
            },
        };
        assert_eq!(
            serde_json::to_value(&partial).unwrap(),
            serde_json::json!({
                "chat_id": 42,
                "elements": {
                    "delivered": [{"index": 0, "message_id": 900}],
                    "failed": [{"index": 1, "error": "PHOTO_INVALID_DIMENSIONS"}],
                    "unconfirmed": [2],
                },
            })
        );
    }

    #[test]
    fn single_line_replaces_controls() {
        let text = "hello\nworld\ttest\rline";
        let normalized = single_line(text);
        assert_eq!(normalized, "hello world test line");
    }

    #[test]
    fn truncate_with_ellipsis_shortens() {
        let text = "abcdefghijklmnopqrstuvwxyz";
        assert_eq!(truncate_with_ellipsis(text, 10), "abcdefg...");
        assert_eq!(truncate_with_ellipsis(text, 3), "...");
        assert_eq!(truncate_with_ellipsis(text, 2), "..");
        assert_eq!(truncate_with_ellipsis(text, 1), ".");
    }

    #[test]
    fn truncate_with_ellipsis_no_change_when_fits() {
        let text = "short";
        assert_eq!(truncate_with_ellipsis(text, 5), "short");
        assert_eq!(truncate_with_ellipsis(text, 10), "short");
    }

    #[test]
    fn strip_ansi_removes_escape_sequences() {
        let text = "\u{1b}[31mred\u{1b}[0m";
        assert_eq!(strip_ansi(text), "red");
    }

    #[test]
    fn max_visible_width_ignores_ansi_and_lines() {
        let text = "short\n\u{1b}[32mverylong\u{1b}[0m";
        assert_eq!(max_visible_width(text), 8);
    }
}
