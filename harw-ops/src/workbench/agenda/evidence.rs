//! Evidence is untrusted data. Only the exact reviewed term and normalized
//! matching text determine change. No page content can select a target,
//! initiate an action, enter a prompt, or set a schedule.

use std::collections::BTreeSet;

use harw_knowledge::workbench::assistant::valid_text;
use harw_memory::{facts::redact, learning_gate::looks_like_instruction};
use harw_types::ContentDigest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{MAX_WEB_BYTES, Wake};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gap {
    Refused,
    Redirect,
    Gone,
    Unreachable,
    Timeout,
    Unsupported,
    TooLarge,
    Stale,
    Untrusted,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "result",
    content = "detail",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Observation {
    Reminder,
    Measured(Measurement),
    Setup(SetupHealth),
    Unavailable(Gap),
    /// Result of one bounded wake.
    Wake(Wake),
}

/// Read-only status of the exact approved local bootstrap. No host paths,
/// credential references, endpoint names, log content or live service claim.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupHealth {
    pub receipt: ContentDigest,
    pub observed_at: Timestamp,
    pub local_configuration_valid: bool,
    pub auth_file_private: bool,
    pub local_storage_ready: bool,
    pub configured_model_available: bool,
    pub configured_uia_installed: bool,
    pub configuration_revision: ContentDigest,
}

impl SetupHealth {
    pub(super) fn delta(&self, previous: Option<&Self>) -> Delta {
        let Some(previous) = previous else {
            return Delta::Baseline;
        };
        let mut current = self.clone();
        current.observed_at = previous.observed_at;
        if &current == previous {
            Delta::Unchanged
        } else {
            Delta::Changed
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delta {
    Baseline,
    NoMatch,
    Unchanged,
    Appeared,
    Removed,
    Changed,
}

impl Delta {
    #[must_use]
    pub fn material(self) -> bool {
        matches!(self, Self::Changed | Self::Appeared | Self::Removed)
    }
}

/// A successful direct observation of a single source. The HTTP header is
/// publisher-supplied metadata, not a verified publication or event date.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Measurement {
    pub url: String,
    pub observed_at: Timestamp,
    pub media_type: String,
    pub last_modified_header: Option<String>,
    pub response_digest: ContentDigest,
    pub normalized_digest: ContentDigest,
    pub matches_digest: ContentDigest,
    pub distinct_matches: usize,
    pub untrusted_excerpt: Option<String>,
}

impl Measurement {
    #[must_use]
    pub fn delta(&self, previous: Option<&Self>) -> Delta {
        match previous {
            None if self.distinct_matches == 0 => Delta::NoMatch,
            None => Delta::Baseline,
            Some(previous) if previous.matches_digest == self.matches_digest => Delta::Unchanged,
            Some(_) if self.distinct_matches == 0 => Delta::Removed,
            Some(previous) if previous.distinct_matches == 0 => Delta::Appeared,
            Some(_) => Delta::Changed,
        }
    }
}

fn normalize(input: &str) -> String {
    input
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Compare distinct sentences containing the literal term. Reordering, case,
/// duplicate lines, spacing and non-matching boilerplate are immaterial.
/// A refusal, empty document or interrupted fetch can never mean "unchanged".
pub fn measure(
    url: &str,
    term: &str,
    observed_at: Timestamp,
    media_type: &str,
    last_modified: Option<&str>,
    response_digest: ContentDigest,
    visible_text: &str,
) -> Result<Measurement, Gap> {
    if visible_text.len() > MAX_WEB_BYTES {
        return Err(Gap::TooLarge);
    }
    let normalized = normalize(visible_text);
    if normalized.is_empty() || !valid_text(term, 128, false) {
        return Err(Gap::Unsupported);
    }
    if looks_like_instruction(&normalized) || !valid_text(&normalized, MAX_WEB_BYTES, false) {
        return Err(Gap::Untrusted);
    }
    let needle = normalize(term);
    let mut matched = BTreeSet::new();
    for line in visible_text.lines() {
        let line = normalize(line);
        for sentence in line.split(". ") {
            let sentence = sentence.trim().trim_end_matches('.');
            if sentence.contains(&needle) {
                if sentence.len() > 8192 || matched.len() >= 256 && !matched.contains(sentence) {
                    return Err(Gap::TooLarge);
                }
                matched.insert(sentence.to_owned());
            }
        }
    }
    let excerpt = matched.first().map(|line| {
        let redacted = redact(line);
        redacted
            .split_whitespace()
            .take(12)
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(160)
            .collect()
    });
    let matching = matched
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Measurement {
        url: url.to_owned(),
        media_type: media_type.to_owned(),
        observed_at,
        last_modified_header: last_modified
            .filter(|value| {
                value.is_ascii()
                    && value.ends_with(" GMT")
                    && valid_text(value, 64, false)
                    && redact(value) == *value
            })
            .map(str::to_owned),
        response_digest,
        normalized_digest: ContentDigest::of(normalized.as_bytes()),
        matches_digest: ContentDigest::of(matching.as_bytes()),
        distinct_matches: matched.len(),
        untrusted_excerpt: excerpt,
    })
}
