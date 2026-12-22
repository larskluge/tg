use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum TgError {
    #[error("Authentication required. Run 'tg auth' first.")]
    NotAuthenticated,

    #[error("Authentication failed: {0}")]
    AuthFailed(String),

    #[error("Chat not found: {0}")]
    ChatNotFound(String),

    #[error("Chat {0} is inaccessible (group may be deleted or restricted)")]
    ChatInaccessible(i64),

    #[error("Contact not found: {0}")]
    ContactNotFound(String),

    #[error("Invalid phone number format")]
    InvalidPhoneNumber,

    #[error("Verification code required")]
    CodeRequired,

    #[error("2FA password required")]
    PasswordRequired,

    #[error("TDLib error: {0}")]
    TdLib(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Environment variable {0} not set")]
    EnvVarMissing(String),

    #[error("{0}")]
    Other(String),

    /// A media send that could not deliver every element, carrying the
    /// per-element record of what it DID deliver.
    ///
    /// The one error here with structured data on it, because it is the one
    /// whose failure is not the whole truth: an album is N independent Telegram
    /// messages, so a failure can coexist with elements already sitting in the
    /// recipient's chat. `serve::dispatch` answers it as
    /// `{"ok": false, "error": ..., "result": <partial>}` — the plain
    /// `ok:false` this replaces is what let a caller conclude "nothing
    /// arrived" and resend the album on top of the delivered files.
    #[error("{message}")]
    PartialSend {
        message: String,
        partial: Box<crate::output::PartialSendResult>,
    },

    /// A request refused for a reason its caller acts on, so the reason travels
    /// as a word as well as a sentence: `serve::dispatch` answers it as
    /// `{"ok": false, "code": ..., "error": ...}`. Nothing was changed.
    #[error("{message}")]
    Refused { refusal: Refusal, message: String },

    /// A request TDLib refused, its error travelling as TDLib gave it:
    /// `serve::dispatch` answers it as `{"ok": false, "code": "refused",
    /// "tdlib": {"code": .., "message": ..}, "error": ...}`. Nothing was
    /// changed. `message` is tg's sentence around TDLib's.
    #[error("{message}")]
    TdLibRefused { message: String, tdlib: TdLibError },
}

/// An error exactly as TDLib answered it: its code (an HTTP-like status, 400
/// for most refusals) and its message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TdLibError {
    pub code: i32,
    pub message: String,
}

impl From<tdlib_rs::types::Error> for TdLibError {
    fn from(e: tdlib_rs::types::Error) -> Self {
        Self {
            code: e.code,
            message: e.message,
        }
    }
}

impl From<tdlib_rs::types::Error> for TgError {
    /// TDLib's error in the sentence [`TgError::TdLib`] gives it, its code kept.
    fn from(e: tdlib_rs::types::Error) -> Self {
        Self::TdLibRefused {
            message: Self::TdLib(e.message.clone()).to_string(),
            tdlib: e.into(),
        }
    }
}

/// Why a request was refused, as the `code` of its failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// TDLib does not know the chat (`getChat`: "Chat not found").
    NotFound,
    /// The chat holds a message later than the caller had seen.
    NewerMessages,
    /// The chat is no one-to-one chat.
    NotPrivate,
    /// The account is no member of the group (it left, or was removed).
    NotAMember,
    /// The chat is no basic group or supergroup.
    NotAGroup,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::NewerMessages => "newer_messages",
            Self::NotPrivate => "not_private",
            Self::NotAMember => "not_a_member",
            Self::NotAGroup => "not_a_group",
        }
    }
}

impl TgError {
    /// The word a caller acts on, for a refusal; `None` for every other error.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::Refused { refusal, .. } => Some(refusal.code()),
            Self::TdLibRefused { .. } => Some("refused"),
            _ => None,
        }
    }

    /// This error from an act on a chat, in the act's words: TDLib's refusal
    /// keeps its code and message, with `refused` as tg's sentence before
    /// TDLib's; any other error, whose outcome is not known, follows
    /// `context` and carries no code.
    pub fn from_act(self, refused: &str, context: &str) -> Self {
        match self {
            Self::TdLibRefused { tdlib, .. } => Self::TdLibRefused {
                message: format!("{refused}: {}", tdlib.message),
                tdlib,
            },
            other => Self::Other(format!("{context}: {other}")),
        }
    }

    /// TDLib's own error, for a refusal that carries it.
    pub fn tdlib_error(&self) -> Option<&TdLibError> {
        match self {
            Self::TdLibRefused { tdlib, .. } => Some(tdlib),
            _ => None,
        }
    }

    /// The structured payload a transport must report ALONGSIDE this error, if
    /// it has one. `None` for every error that left nothing behind.
    pub fn partial_send(&self) -> Option<&crate::output::PartialSendResult> {
        match self {
            Self::PartialSend { partial, .. } => Some(partial),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, TgError>;
