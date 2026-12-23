//! Closed, data-only vocabulary shared by the owner review and the composer.
//! No free-form output from a model is stored as a learned field.

use harw_core::turn_loop::PersonalTurnPurpose;
use harw_memory::facts::Sensitivity;
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

use super::PersonaFields;

/// The scope comes from the authenticated turn adapter, never a project name
/// or a role supplied in conversation text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PreferenceScope {
    #[default]
    Instance,
    Converse,
    Explain,
    ExploreIdea,
    Draft,
    Plan,
}

impl From<PersonalTurnPurpose> for PreferenceScope {
    fn from(purpose: PersonalTurnPurpose) -> Self {
        match purpose {
            PersonalTurnPurpose::Converse => Self::Converse,
            PersonalTurnPurpose::Explain => Self::Explain,
            PersonalTurnPurpose::ExploreIdea => Self::ExploreIdea,
            PersonalTurnPurpose::Draft => Self::Draft,
            PersonalTurnPurpose::Plan => Self::Plan,
            // No scope of its own, so the ordinary style applies.
            PersonalTurnPurpose::Setup => Self::Converse,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PreferenceField {
    CommunicationStyle,
    Interests,
    SelfDescription,
    WorkingStyle,
}

impl PreferenceField {
    pub const ALL: [Self; 4] = [
        Self::CommunicationStyle,
        Self::Interests,
        Self::SelfDescription,
        Self::WorkingStyle,
    ];

    pub fn subject(self) -> &'static str {
        match self {
            Self::CommunicationStyle => "interaction",
            Self::Interests | Self::SelfDescription => "assistant",
            Self::WorkingStyle => "work",
        }
    }

    /// Every learned value is one of the fixed harmless words below, without
    /// any personal detail. A new field must choose its own classification.
    pub const fn sensitivity(self) -> Sensitivity {
        match self {
            Self::CommunicationStyle
            | Self::Interests
            | Self::SelfDescription
            | Self::WorkingStyle => Sensitivity::Normal,
        }
    }
}

/// A verified work receipt can support a modest descriptive observation. It
/// cannot claim success of the owner's objective, grant tools or issue orders.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PreferenceValue {
    Concise,
    Detailed,
    Conversational,
    Formal,
    Music,
    Science,
    Literature,
    Art,
    VerifiedCheckpoint,
    EvidenceFirst,
    AttemptAware,
}

impl PreferenceValue {
    pub fn field(self) -> PreferenceField {
        match self {
            Self::Concise | Self::Detailed | Self::Conversational | Self::Formal => {
                PreferenceField::CommunicationStyle
            }
            Self::Music | Self::Science | Self::Literature | Self::Art => {
                PreferenceField::Interests
            }
            Self::VerifiedCheckpoint => PreferenceField::SelfDescription,
            Self::EvidenceFirst | Self::AttemptAware => PreferenceField::WorkingStyle,
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Concise => "concise",
            Self::Detailed => "detailed",
            Self::Conversational => "conversational",
            Self::Formal => "formal",
            Self::Music => "music",
            Self::Science => "science",
            Self::Literature => "literature",
            Self::Art => "art",
            Self::VerifiedCheckpoint => {
                "I am a personal assistant with a verified read-only work checkpoint."
            }
            Self::EvidenceFirst => {
                "Evidence-based reporting with separate verification and owner acceptance."
            }
            Self::AttemptAware => {
                "Attempt-specific reporting with separate verification and owner acceptance."
            }
        }
    }
}

/// Minimal approved projection of a source-bound record. The evidence ID is
/// local bookkeeping and is never part of a provider's presentation data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopedPreference {
    pub source: ContentDigest,
    pub scope: PreferenceScope,
    pub value: PreferenceValue,
    pub explicit: bool,
}

/// Resolve *defaults*. A live request stays in the user message and is never
/// persisted as evidence by this resolver. Do not break ties by recency.
pub fn resolve_preference(
    records: &[ScopedPreference],
    field: PreferenceField,
    scope: PreferenceScope,
    once: Option<PreferenceValue>,
) -> Option<PreferenceValue> {
    if let Some(value) = once.filter(|value| value.field() == field) {
        return Some(value);
    }
    let mut selected = None;
    let mut best = None;
    for record in records.iter().filter(|record| {
        record.value.field() == field
            && (record.scope == scope || record.scope == PreferenceScope::Instance)
    }) {
        let rank = (record.explicit, record.scope == scope);
        if best.is_none_or(|current| rank > current) {
            best = Some(rank);
            selected = Some(record.value);
        } else if best == Some(rank) && selected != Some(record.value) {
            selected = None;
        }
    }
    selected
}

pub(super) fn project(
    fields: &mut PersonaFields,
    owner: &PersonaFields,
    records: &[ScopedPreference],
    scope: PreferenceScope,
) {
    for field in PreferenceField::ALL {
        if owner.owns(field) {
            continue;
        }
        let Some(value) = resolve_preference(records, field, scope, None) else {
            continue;
        };
        let text = value.description().to_owned();
        match field {
            PreferenceField::CommunicationStyle => fields.communication_style = Some(text),
            PreferenceField::Interests => {
                let interests = fields.interests.get_or_insert_default();
                if !interests.contains(&text) {
                    interests.push(text);
                }
            }
            PreferenceField::SelfDescription => {
                fields.self_description.get_or_insert(text);
            }
            PreferenceField::WorkingStyle => fields.working_style = Some(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_learned_field_is_classified() {
        for field in PreferenceField::ALL {
            assert_eq!(field.sensitivity(), Sensitivity::Normal);
        }
    }

    #[test]
    fn a_setup_question_uses_the_style_of_a_conversation() {
        assert_eq!(
            PreferenceScope::from(PersonalTurnPurpose::Setup),
            PreferenceScope::Converse
        );
    }

    #[test]
    fn current_request_then_explicit_then_specific_with_neutral_conflicts() {
        use PreferenceField::CommunicationStyle;
        use PreferenceScope::{Converse, Instance, Plan};
        use PreferenceValue::{Concise, Conversational, Detailed};
        let row = |scope, value, explicit| ScopedPreference {
            source: ContentDigest::of(b"fixture"),
            scope,
            value,
            explicit,
        };
        let mut records = vec![row(Instance, Detailed, true), row(Converse, Concise, false)];
        assert_eq!(
            resolve_preference(&records, CommunicationStyle, Converse, None),
            Some(Detailed)
        );
        records.push(row(Converse, Conversational, true));
        assert_eq!(
            resolve_preference(&records, CommunicationStyle, Converse, None),
            Some(Conversational)
        );
        assert_eq!(
            resolve_preference(&records, CommunicationStyle, Plan, None),
            Some(Detailed)
        );
        assert_eq!(
            resolve_preference(&records, CommunicationStyle, Plan, Some(Concise)),
            Some(Concise)
        );
        assert_eq!(
            resolve_preference(&records, CommunicationStyle, Plan, None),
            Some(Detailed)
        );
        records.push(row(Converse, Detailed, true));
        assert_eq!(
            resolve_preference(&records, CommunicationStyle, Converse, None),
            None
        );
        records.reverse();
        assert_eq!(
            resolve_preference(&records, CommunicationStyle, Converse, None),
            None
        );
    }
}
