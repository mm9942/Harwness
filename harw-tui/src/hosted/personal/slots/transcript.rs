//! Local copy of the conversation for offline reading. It is off until the
//! owner turns it on for one assistant.

use crate::i18n::{tr_args_for, tr_for};
use harw_config::UiLanguage;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    Open,
    /// Turning it off deletes the copy.
    Set {
        on: bool,
        /// Digest of the selection on display.
        review: Option<String>,
    },
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_transcript.title", "Offline copy")
}

/// Fixed size and age of the copy.
#[derive(Clone, Copy)]
pub struct Limits {
    pub messages: usize,
    pub conversations: usize,
    pub days: i64,
}

#[must_use]
pub fn state(language: UiLanguage, on: bool) -> &'static str {
    let (key, english) = if on {
        (
            "uia_transcript.on",
            "The offline copy is on for this assistant.",
        )
    } else {
        (
            "uia_transcript.off",
            "The offline copy is off for this assistant.",
        )
    };
    tr_for(language, key, english)
}

/// `None` means that this conversation has no copy yet.
#[must_use]
pub fn saved(language: UiLanguage, time: Option<&str>) -> String {
    match time {
        Some(time) => tr_args_for(
            language,
            "uia_transcript.saved",
            "This conversation was last saved: {time}",
            &[("time", time)],
        ),
        None => tr_for(
            language,
            "uia_transcript.nothing_saved",
            "Nothing is saved for this conversation yet. Open its newest messages to save them.",
        )
        .to_owned(),
    }
}

#[must_use]
pub fn limits(language: UiLanguage, limits: Limits) -> String {
    tr_args_for(
        language,
        "uia_transcript.limits",
        "It holds the newest {messages} messages of up to {conversations} conversations, for {days} days at most.",
        &[
            ("messages", &limits.messages.to_string()),
            ("conversations", &limits.conversations.to_string()),
            ("days", &limits.days.to_string()),
        ],
    )
}

#[must_use]
pub fn switch(language: UiLanguage, on: bool) -> &'static str {
    let (key, english) = if on {
        ("uia_transcript.turn_on", "Turn on the offline copy")
    } else {
        (
            "uia_transcript.turn_off",
            "Turn off and delete the offline copy",
        )
    };
    tr_for(language, key, english)
}

/// What the owner confirms before anything is saved.
#[must_use]
pub fn question(language: UiLanguage, name: &str, limits: Limits) -> String {
    tr_args_for(
        language,
        "uia_transcript.question",
        "Save an encrypted copy of your conversation with {name} on this device? It holds the newest {messages} messages of up to {conversations} conversations, for {days} days at most. The saved messages are deleted when you turn the copy off, choose another assistant, or this device loses access, its profile or its key.",
        &[
            ("name", name),
            ("messages", &limits.messages.to_string()),
            ("conversations", &limits.conversations.to_string()),
            ("days", &limits.days.to_string()),
        ],
    )
}

/// First line of the offline view.
#[must_use]
pub fn notice(language: UiLanguage, time: &str) -> String {
    tr_args_for(
        language,
        "uia_transcript.notice",
        "No connection. This is a saved copy and not the current state. Last confirmed: {time}",
        &[("time", time)],
    )
}

#[must_use]
pub fn read_only(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_transcript.read_only",
        "Read only. Sending and changing works again once you are connected.",
    )
}

/// The only step that the interactive offline view offers.
#[must_use]
pub fn keys(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_transcript.keys",
        "F5 Try the connection again",
    )
}

/// Below the messages if at least one of them has more parts.
#[must_use]
pub fn more(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_transcript.more",
        "Some messages are cut here. You can read the rest once you are connected.",
    )
}

#[must_use]
pub fn not_saved(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_transcript.not_saved",
        "The offline copy could not be saved. Open “Offline copy” to see whether it is still on.",
    )
}

#[must_use]
pub fn not_removed(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_transcript.not_removed",
        "The offline copy could not be deleted. Check the storage of this device and try again.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    type Catalog = BTreeMap<String, BTreeMap<String, String>>;

    fn catalog() -> serde_json::Result<Catalog> {
        serde_json::from_str(include_str!("../../../locales/uia_transcript.json"))
    }

    /// Every key of this file with the English text that follows it.
    fn used() -> BTreeMap<&'static str, &'static str> {
        include_str!("transcript.rs")
            .split("\"uia_transcript.")
            .skip(1)
            .filter_map(|rest| {
                let (name, rest) = rest.split_once('"')?;
                let rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
                let (english, _) = rest.strip_prefix('"')?.split_once('"')?;
                Some((name, english))
            })
            .filter(|(name, _)| {
                !name.is_empty() && name.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
            })
            .collect()
    }

    #[test]
    fn the_english_text_is_the_one_of_the_catalog() -> Result<(), serde_json::Error> {
        let catalog = catalog()?;
        let used = used();
        assert_eq!(used.len(), catalog.len());
        for (name, english) in used {
            let texts = catalog.get(&format!("uia_transcript.{name}"));
            let known = texts.and_then(|texts| texts.get("en"));
            assert_eq!(known.map(String::as_str), Some(english), "{name}");
        }
        Ok(())
    }

    #[test]
    fn every_language_has_every_text_with_the_same_arguments() -> Result<(), serde_json::Error> {
        let codes: BTreeSet<_> = UiLanguage::ALL.map(UiLanguage::as_str).into();
        for (key, texts) in catalog()? {
            let known: BTreeSet<_> = texts.keys().map(String::as_str).collect();
            assert_eq!(known, codes, "{key}");
            for argument in [
                "{time}",
                "{name}",
                "{messages}",
                "{conversations}",
                "{days}",
            ] {
                let wanted = texts["en"].matches(argument).count();
                for (code, text) in &texts {
                    assert!(!text.trim().is_empty(), "{key} {code}");
                    assert_eq!(text.matches(argument).count(), wanted, "{key} {code}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn an_unsaved_conversation_never_names_a_time() {
        let english = UiLanguage::English;
        assert!(saved(english, None).starts_with("Nothing is saved"));
        assert!(saved(english, Some("2030-01-01T10:00:00Z")).ends_with("2030-01-01T10:00:00Z"));
        assert_ne!(state(english, true), state(english, false));
        assert_ne!(switch(english, true), switch(english, false));
    }
}
