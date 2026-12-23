//! Messages that the personal assistant of the owner sent into a chat. The
//! host starts their text with a fixed marker. Only the display replaces it:
//! stored text, digests, exports and proofs keep it. Use these helpers only
//! for messages of the user side, never for an answer of the agent.

use std::borrow::Cow;

use harw_config::UiLanguage;

use crate::i18n::tr_for;

/// Equal to `STEER_MARKER` of the session host, which this crate does not
/// know. A test in `harw-cli` compares both.
pub const MARKER: &str = "[harw-assistant] ";

/// The instruction without its marker, or `None` for any other message.
#[must_use]
pub fn instruction(text: &str) -> Option<&str> {
    text.strip_prefix(MARKER)
}

/// Shown in place of the marker.
#[must_use]
pub fn label(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_sessions.sent_by_assistant",
        "Sent by the assistant",
    )
}

/// The text for the display. Any other message stays exactly as it is.
#[must_use]
pub fn shown(language: UiLanguage, text: &str) -> Cow<'_, str> {
    instruction(text).map_or(Cow::Borrowed(text), |rest| {
        Cow::Owned(format!("[{}] {rest}", label(language)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_marker_at_the_start_counts() {
        assert_eq!(
            instruction("[harw-assistant] Run the tests\nthen stop"),
            Some("Run the tests\nthen stop")
        );
        for text in [
            "",
            "Run the tests",
            "[harw-assistant]",
            "[harw-assistant]Run the tests",
            " [harw-assistant] Run the tests",
            "[Harw-Assistant] Run the tests",
            "Run the tests\n[harw-assistant] and stop",
        ] {
            assert_eq!(instruction(text), None, "{text:?}");
            assert!(matches!(
                shown(UiLanguage::English, text),
                Cow::Borrowed(same) if same == text
            ));
        }
    }

    #[test]
    fn the_label_replaces_nothing_but_the_marker() {
        let text = format!("{MARKER}First line\n{MARKER}second line");
        assert_eq!(
            shown(UiLanguage::English, &text),
            "[Sent by the assistant] First line\n[harw-assistant] second line"
        );
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn the_label_is_translated() {
        assert_ne!(label(UiLanguage::German), label(UiLanguage::English));
        assert_ne!(label(UiLanguage::Japanese), label(UiLanguage::English));
    }
}
