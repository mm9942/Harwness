//! Catalog of the descriptive note fields. The built-in set is closed. The
//! owner can add fields of the same kind within fixed limits. A field carries
//! no permission. Its automatic mode is a reviewed setting of one instance and
//! never a part of the field.

use harw_memory::facts::Sensitivity;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::claim::ClaimSource;

pub const MAX_CLAIM_CHARS: u16 = 400;
pub const MAX_FIELD_ENTRIES: u8 = 16;
pub const MAX_FIELD_DAYS: u16 = 3650;

const OWNER_PREFIX: &str = "own_";
const MAX_FIELD_ID_BYTES: usize = 40;

/// Whom the notes of a field describe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimSubject {
    Assistant,
    User,
    Interaction,
}

/// Who may write into a field. Only an Owner device makes a note active, or an
/// automatic mode that it reviewed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimUpdate {
    /// Only an Owner device writes this field.
    Owner,
    /// Other devices may propose a note for the owner's review.
    Review,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceRule {
    /// Only what the owner entered or wrote. A work result cannot support it.
    OwnerWords,
    /// A verified work result is enough as well.
    VerifiedWork,
}

impl EvidenceRule {
    pub fn accepts(self, source: &ClaimSource) -> bool {
        match self {
            Self::OwnerWords => !matches!(source, ClaimSource::VerifiedWork { .. }),
            Self::VerifiedWork => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldSpec {
    pub subject: ClaimSubject,
    pub max_chars: u16,
    pub max_entries: u8,
    pub update: ClaimUpdate,
    pub evidence: EvidenceRule,
    /// The classification of a note that names none itself.
    pub sensitivity: Sensitivity,
    /// The longest time a note stays valid. None means without an end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_days: Option<u16>,
}

impl FieldSpec {
    pub fn valid(&self) -> bool {
        (1..=MAX_CLAIM_CHARS).contains(&self.max_chars)
            && (1..=MAX_FIELD_ENTRIES).contains(&self.max_entries)
            && self
                .max_days
                .is_none_or(|days| (1..=MAX_FIELD_DAYS).contains(&days))
    }

    /// The latest end of a note observed at this time. None means that the
    /// field demands no end.
    pub fn latest_end(&self, observed_at: Timestamp) -> Option<Timestamp> {
        self.max_days.map(|days| {
            observed_at
                .checked_add(SignedDuration::from_hours(24 * i64::from(days)))
                .unwrap_or(Timestamp::MAX)
        })
    }
}

const fn spec(
    subject: ClaimSubject,
    max_chars: u16,
    max_entries: u8,
    update: ClaimUpdate,
    evidence: EvidenceRule,
    sensitivity: Sensitivity,
    max_days: Option<u16>,
) -> FieldSpec {
    FieldSpec {
        subject,
        max_chars,
        max_entries,
        update,
        evidence,
        sensitivity,
        max_days,
    }
}

pub const BUILT_IN: [(&str, FieldSpec); 11] = {
    use ClaimSubject::{Assistant, Interaction, User};
    use ClaimUpdate::{Owner, Review};
    use EvidenceRule::{OwnerWords, VerifiedWork};
    use Sensitivity::{Normal, Unspecified};
    [
        (
            "personality_profile",
            spec(Assistant, 300, 4, Review, OwnerWords, Normal, None),
        ),
        (
            "identity_narrative",
            spec(Assistant, 400, 2, Owner, OwnerWords, Normal, None),
        ),
        (
            "user_understanding",
            spec(User, 240, 12, Review, OwnerWords, Unspecified, Some(365)),
        ),
        (
            "strengths",
            spec(Assistant, 200, 6, Review, VerifiedWork, Normal, Some(180)),
        ),
        (
            "limitations",
            spec(Assistant, 200, 6, Review, VerifiedWork, Normal, Some(180)),
        ),
        (
            "lessons_learned",
            spec(Assistant, 400, 12, Review, VerifiedWork, Normal, Some(180)),
        ),
        (
            "development_goals",
            spec(Assistant, 240, 6, Review, VerifiedWork, Normal, Some(180)),
        ),
        (
            "open_questions",
            spec(
                Interaction,
                240,
                8,
                Review,
                OwnerWords,
                Unspecified,
                Some(90),
            ),
        ),
        (
            "current_focus",
            spec(
                Interaction,
                240,
                3,
                Review,
                OwnerWords,
                Unspecified,
                Some(30),
            ),
        ),
        (
            "shared_history",
            spec(Interaction, 300, 12, Review, OwnerWords, Unspecified, None),
        ),
        (
            "cooperation_preferences",
            spec(Interaction, 240, 8, Review, OwnerWords, Normal, None),
        ),
    ]
};

pub fn built_in(id: &str) -> Option<FieldSpec> {
    BUILT_IN
        .iter()
        .find_map(|(name, spec)| (*name == id).then_some(*spec))
}

/// Whether the owner may add a field with this name. The prefix keeps it apart
/// from every built-in field that a later version adds.
pub fn owner_field_id(id: &str) -> bool {
    id.starts_with(OWNER_PREFIX)
        && (OWNER_PREFIX.len() + 1..=MAX_FIELD_ID_BYTES).contains(&id.len())
        && id
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_'))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn every_built_in_field_is_distinct_and_within_the_limits() {
        let names: BTreeSet<_> = BUILT_IN.iter().map(|(id, _)| *id).collect();
        assert_eq!(names.len(), 11);
        for (id, spec) in BUILT_IN {
            assert!(spec.valid(), "{id}");
            assert_eq!(built_in(id), Some(spec));
            assert!(!owner_field_id(id), "{id}");
        }
        assert!(built_in("own_travel").is_none());
        let spec = BUILT_IN[0].1;
        for wrong in [
            FieldSpec {
                max_chars: 0,
                ..spec
            },
            FieldSpec {
                max_chars: MAX_CLAIM_CHARS + 1,
                ..spec
            },
            FieldSpec {
                max_entries: 0,
                ..spec
            },
            FieldSpec {
                max_entries: MAX_FIELD_ENTRIES + 1,
                ..spec
            },
            FieldSpec {
                max_days: Some(0),
                ..spec
            },
            FieldSpec {
                max_days: Some(MAX_FIELD_DAYS + 1),
                ..spec
            },
        ] {
            assert!(!wrong.valid(), "{wrong:?}");
        }
    }

    #[test]
    fn an_owner_field_needs_its_prefix_and_plain_characters() {
        let longest = format!("own_{}", "a".repeat(36));
        for id in ["own_travel", "own_1", longest.as_str()] {
            assert!(owner_field_id(id), "{id}");
        }
        let over = format!("{longest}a");
        for id in [
            "travel",
            "own_",
            "own_A",
            "own_a-b",
            "own_é",
            "",
            over.as_str(),
        ] {
            assert!(!owner_field_id(id), "{id}");
        }
    }
}
