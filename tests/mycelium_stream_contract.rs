//! `tg stream`'s contract with its reader, Mycelium's Telegram stream
//! consumer (`~/code/mycelium/apps/mycelium/lib/mycelium/adapters/telegram/stream.ex`):
//! both sides name the same events, and an event tg rings that Mycelium does
//! not handle yet reaches its catch-all clause, which ignores it. Read where
//! Mycelium is checked out (the Mac); where it is not (CI), the test says so
//! and checks nothing.

use std::collections::BTreeSet;
use std::path::PathBuf;

use tg::serve::StreamEvent;
use tg::user_profile::UserProfile;

const MYCELIUM_STREAM: &str =
    "code/mycelium/apps/mycelium/lib/mycelium/adapters/telegram/stream.ex";

/// Every event `tg serve` rings, by its name on the wire.
fn tg_events() -> BTreeSet<String> {
    [
        StreamEvent::NewMessage {
            chat_id: 1,
            message_id: 1,
        },
        StreamEvent::MessageEdited {
            chat_id: 1,
            message_id: 1,
        },
        StreamEvent::MessagesDeleted {
            chat_id: 1,
            message_ids: vec![1],
        },
        StreamEvent::ChatLastMessage {
            chat_id: 1,
            message_id: None,
        },
        StreamEvent::MessageReactions {
            chat_id: 1,
            message_id: 1,
        },
        StreamEvent::UserProfile(UserProfile {
            id: 555_000_111,
            first_name: "Olga".to_string(),
            last_name: String::new(),
            usernames: vec![],
            phone_number: None,
        }),
        StreamEvent::Lagged { skipped: 1 },
        StreamEvent::Heartbeat {},
    ]
    .iter()
    .map(|e| {
        let frame: serde_json::Value = serde_json::from_str(&e.to_line().unwrap()).unwrap();
        frame["event"].as_str().unwrap().to_string()
    })
    .collect()
}

/// The words of the `~w(...)` list that `opening`, ending in `~w(`, opens in
/// `source`.
fn sigil_words<'a>(source: &'a str, opening: &str) -> Vec<&'a str> {
    let start = source
        .find(opening)
        .unwrap_or_else(|| panic!("Mycelium's stream.ex has no `{opening}`"))
        + opening.len();
    let close = source[start..].find(')').expect("the ~w( list closes");
    source[start..start + close].split_whitespace().collect()
}

#[test]
fn every_event_tg_rings_is_one_mycelium_handles_or_ignores() {
    let Some(home) = std::env::var_os("HOME") else {
        eprintln!("HOME is not set: Mycelium's side of the stream contract is not checked");
        return;
    };
    let path = PathBuf::from(home).join(MYCELIUM_STREAM);
    let Ok(source) = std::fs::read_to_string(&path) else {
        eprintln!(
            "{} is not checked out here: Mycelium's side of the stream contract is not checked",
            path.display()
        );
        return;
    };

    // `@known_events @chat_events ++ ~w(...)`: every event it parses.
    let mut known: BTreeSet<String> = sigil_words(&source, "@chat_events ~w(")
        .into_iter()
        .map(str::to_string)
        .collect();
    known.extend(
        sigil_words(&source, "@known_events @chat_events ++ ~w(")
            .into_iter()
            .map(str::to_string),
    );
    let tg = tg_events();

    let never_rung: Vec<_> = known.difference(&tg).collect();
    assert!(
        never_rung.is_empty(),
        "Mycelium handles events tg never rings: {never_rung:?}"
    );

    let unhandled: Vec<_> = tg.difference(&known).collect();
    if !unhandled.is_empty() {
        // Its catch-all: an event it does not know is logged and dropped,
        // never treated as an invalid frame that ends the stream.
        assert!(
            source.contains("defp handle_event(state, event, _data) do")
                && source.contains("Ignored unknown event"),
            "tg rings {unhandled:?}, which Mycelium neither handles nor ignores"
        );
    }

    // The message events Mycelium has read since 0.12.0 are all still rung.
    for event in [
        "new_message",
        "message_edited",
        "messages_deleted",
        "chat_last_message",
        "message_reactions",
        "lagged",
        "heartbeat",
    ] {
        assert!(tg.contains(event), "tg no longer rings {event}");
        assert!(known.contains(event), "Mycelium no longer handles {event}");
    }
}
